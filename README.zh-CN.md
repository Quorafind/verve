# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/verve-icons/verve-bw-mark-white.svg"><img src="assets/verve-icons/verve-bw-mark-black.svg" width="38" height="38" align="middle" alt=""></picture> Verve

**Verve 是一款用 Rust 从零构建的 GPU 加速浏览器。**

从加载网页、执行 JavaScript 到图文排版和窗口合成，Verve 都使用自己的 Rust 浏览器引擎，无需 Chromium 或 V8。围绕这套引擎，Verve 还提供 JavaScript 和 TypeScript 运行时、[嵌入式 WebView](crates/verve-webview/)、桌面应用框架和[在线实验室](https://verve.rs/#sandbox)。

[下载浏览器](https://github.com/Quorafind/verve/releases?q=browser-v) · [从源码构建](#从源码构建) · [文档目录](docs/README.md) · [更新日志](CHANGELOG.md) · [English README](README.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Browser CI Rust 1.99.1](https://img.shields.io/badge/browser%20CI-Rust%201.99.1-orange.svg)](.github/workflows/browser-release.yml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

## 快速上手

从[浏览器发布页](https://github.com/Quorafind/verve/releases?q=browser-v) 下载对应系统和架构（x64 或 arm64）的 `verve-browser-v…` 压缩包。解压后，Windows 用户双击 `verve-browser.exe`，macOS 用户打开 `Verve Browser.app`，Linux 用户运行 `./verve-browser`。macOS 0.2.2 及更早版本请运行压缩包中的 `./verve-browser`。

**Browser 0.2.4 默认使用 Rune 界面**，各平台标准压缩包和 Windows 在线、离线安装程序均已包含。按 **F12**（macOS 可按 **⌥⌘I**）打开 Verve Console。在 **Elements** 查看 DOM 树和计算样式，在 **Network**、**Storage**、**Cache** 和 **Files** 查看网络请求、存储、缓存和文件。

[Browser 0.2.3](https://github.com/Quorafind/verve/releases/tag/browser-v0.2.3) 和 [Electron 39.2.0-verve.8](https://github.com/Quorafind/verve/releases/tag/electron-v39.2.0-verve.8) 的 macOS 包已使用 Developer ID 签名并通过 Apple 公证。如果之前下载过这两个版本，请重新下载对应架构的 `darwin` 压缩包，并用更新后的 `SHASUMS256.txt` 校验。以 `.bak` 结尾的文件是公证前的备份。

将 `verve-browser` 加入 PATH 后，可以从命令行打开网站，也可以离线截取内置起始页。

```sh
verve-browser https://verve.rs
verve-browser --check verve://start --web-fonts --screenshot start.png
```

也可以直接在[在线实验室](https://verve.rs/#sandbox) 修改 HTML、CSS 和 JavaScript，查看实时渲染结果。实验室通过 WebAssembly 在当前浏览器中本地运行 Verve 引擎。

### 复制卡顿或崩溃报告

打开 **F12 → Performance**（面板较窄时显示 **Perf**）查看当前标签页的性能快照。点 **Refresh** 可以更新数据，网页会保持原样。点 **Copy report** 可复制报告。

遇到页面卡顿或 **This tab stopped unexpectedly** 时，**先复制报告，再刷新**。在出问题的标签页按 **Ctrl+Shift+P**（macOS 为 **⇧⌘P**），也可以选择 **Library → Copy Feedback Report**，或在命令栏搜索 `>feedback`。报告只复制到剪贴板，不会自动上传。报告不含网址、标题、输入文字或控制台内容。分享前请先粘贴到文本编辑器检查。

报告记录加载进度、输入和帧延迟、已完成且耗时至少 50 毫秒的阶段，以及可获取的渲染进程退出信息。要用新会话连续访问同一公开网址两次，并保存两份报告，可以运行以下命令。它会重新访问网页，无法还原先前标签页的现场。

```sh
verve-browser --check https://example.org/ --web-fonts --feedback --repeat-once > feedback.txt
```

详见[快速反馈与报告解读](docs/browser-feedback.md)和[更新日志](CHANGELOG.md)。

### 在 Rune 中使用 Chrome 扩展（插件）

标准版 `verve-browser` 支持部分 **Chrome Manifest V2 和 V3 扩展**。使用 `--load-extension` 指定解压后的扩展目录、ZIP 或 CRX 文件。以下示例在浏览器解压目录下的 PowerShell 中运行，请将 `my-extension.zip` 换成自己的扩展文件名。

```powershell
.\verve-browser.exe --load-extension ".\my-extension.zip"
```

不同扩展的兼容程度有所差异。现有测试覆盖 [Dark Reader 动态深色主题](crates/verve-extensions/tests/darkreader_compat.rs)、[uBlock Origin Lite 过滤规则和 uBlock Origin 后台启动](crates/verve-extensions/tests/ublock_compat.rs)。更多细节见[扩展兼容范围](docs/browser-extensions.md)。

## 从源码构建

浏览器（GPUI 与 Rune 前端）和 Electron 发布流程均使用 Rust 1.99.1。Linux 用户需先安装 [CI 使用的系统开发库](.github/workflows/browser-release.yml)。在仓库根目录运行以下命令。

```sh
cargo build --locked --release -p verve-browser --bin verve-browser --features jit
./target/release/verve-browser https://verve.rs
```

运行 `cargo browser-window --demo --cpu --snap target/window.png` 可离线截取 Rune 整窗。开发者仍可通过 `cargo browser-rune` 单独编译 `verve-browser-rune`。共用的浏览器控件和窗口测试见[浏览器 GUI 接入指南](docs/browser-gui.zh-CN.md)。

桌面默认构建启用 [`renderer-process`](docs/renderer-process.zh-CN.md)。每个已加载的外部网页都有独立的渲染进程。标签页渲染进程异常退出后，可以重新加载该标签页并保留浏览历史。仍可显式构建单进程版。

按 `Ctrl+Shift+U` 可将面板拖到左栏、顶部或右栏。Verve Electron 可用 `browser-components` 按窗口挂载控件，详见[布局与主进程接入](docs/browser-components.zh-CN.md)和[离线演示](examples/showcase/electron/06-browser-components/README.md)。

## 网页如何呈现在屏幕上

1. **加载资源并运行脚本**。`verve-net` 获取网页资源，各标签页通过独立的隔离环境运行 [Bushtit JavaScript 引擎](crates/boa/)。启用 JIT 的构建会限制各标签页的机器码用量，也支持通过 `--jitless` 关闭 JIT。
2. **计算样式和布局**。`verve-dom` 构建 DOM 并应用 CSS。`verve-layout` 结合 Taffy 布局和文字排版生成绘制清单。
3. **绘制与合成**。`verve-page` 协调页面资源和 HTML5 媒体，支持 MSE。GPUI 和 Rune 共用 `verve-webview` 的绘制代码，在 GPU 上合成图层。设备或效果不支持时可回退到软件绘制。`verve-gpu` 通过 wgpu 提供 WebGL 1/2 和 WebGPU。

浏览器可以让后台标签页休眠或释放其内存。浏览器 v0.2.0 还会在 SVG 延迟重绘时保留滚动位置，跟踪跨 SVG 的渐变引用，并在内容跨越视口边缘时复用符合条件的圆角卡片。

## Verve 生态

命令行工具和嵌入式运行时复用浏览器的 JavaScript 引擎，桌面应用还共用 DOM、布局和 GPU 绘制代码。脚本引擎包含字节码解释器、基线 JIT、基于 Cranelift 的优化 JIT、Immix 分代垃圾回收器和持久化字节码缓存。

### JavaScript 和 TypeScript 命令行工具

[`verve`](docs/verve-cli.md) 是一个可直接运行脚本、服务和工具的单文件程序。

- **原生 Node 22 + Web API**：支持 CommonJS 与 ESM 双向互操作（`exports`/`imports`、条件导出、`require(esm)`）、Node-API（N-API v10）`.node` 原生插件，完整内置 `fs`、`path`、`os`、`crypto`（摘要、HMAC、PBKDF2/HKDF/scrypt、AES、RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519）、`zlib`（gzip/deflate/brotli）、`stream`、`buffer`、`http`/`https`、`tls`（rustls）、`net`、`dgram`、`dns`、`child_process`、`worker_threads`、`vm`、`util`、`assert`、`async_hooks`、`readline`，以及 `fetch`、`WebSocket`、Web Streams、WebCrypto、`URL`/`URLPattern`、`Origin`、`MessageChannel`/`BroadcastChannel`、`Blob`/`File`、`Intl`、`WebAssembly`（wasmi）与 `indexedDB`。
- **零配置运行 TypeScript**：直接运行 `.ts`、`.mts`、`.cts`（基于 `oxc` 原地类型擦除，遇到 `enum` / 构造参数属性自动降级转译）。
- **内置包安装器（`verve install`）**：不依赖 Node 或 npm，直接解析 `package.json` 与 `package-lock.json`（v3）、校验 SHA-512 完整性并安装 `node_modules`，且绝不执行不可信的 `postinstall` 脚本。
- **默认零信任权限沙盒**：默认拦截未授权的磁盘读写、联网与子进程调用（抛 `ERR_ACCESS_DENIED`），同时兼容 Deno 风格参数（`--allow-read`、`--allow-write`、`--allow-net`、`--allow-run`、`-A`）与 Node 风格参数（`--permission`、`--allow-fs-read`、`--allow-fs-write`）。
- **默认持久化代码缓存**：重复运行脚本自动命中本地字节码缓存。

```sh
# 零配置直接运行 JavaScript 或 TypeScript
verve run --allow-read=. app.ts
verve run --allow-net server.mjs
verve run -e "console.log(process.versions)"

# 一键授予全部权限（兼容 Deno 写法）
verve run -A script.js

# 无需 Node / npm 直接安装 package.json 依赖
verve install
```

完整命令行参数与 API 支持说明见 [docs/verve-cli.md](docs/verve-cli.md)。

### 使用 `@verve/electron` 运行桌面应用

`electron` 默认已启用 [`renderer-process`](docs/electron/README.md)，每份文档通过同一可执行文件启动独立子进程实现崩溃隔离，并保留原进程内渲染线程作为显式回退选项（`--no-default-features --features jit`）。每个隔离环境拥有独立堆，通过结构化克隆传递消息。Electron 39 API 的支持情况和已知差异见[兼容性矩阵](docs/electron/compat.md)。

浏览器通过 Oxc 将网页脚本和模块直接编译为 Boa 字节码。Electron 可单独启用 `oxc-direct`，仅对关闭 Node 集成且没有窗口或会话预加载脚本的网页生效。

单文件轻量可执行程序（含 JIT v2 与 N-API v10），对齐 Electron 39.2.0 API（`app`、`BrowserWindow`、`webContents`、`webFrameMain`、`ipcMain`/`ipcRenderer`、`contextBridge`、`preload`、`protocol`、`session`、`net`、`dialog`、`Menu`、`Tray`、`clipboard`、`shell`、`screen`、`nativeTheme`、`nativeImage`、`safeStorage`、`globalShortcut`、`Notification`、`utilityProcess`、Electron Fuses 与 `.asar` 完整性校验）。

1. **直接运行 `.asar`（最快体验方式）**：
   ```sh
   ./electron path/to/app.asar
   # 或者直接双击打开 electron.exe，把任意 .asar 文件拖进窗口即可启动。
   ```
2. **在现有 Electron 项目中使用 npm 别名**：
   ```sh
   npm i -D electron@npm:@verve/electron
   npx electron .
   ```
   已实测兼容 `electron-builder`（配置 `electronDist: "node_modules/electron/dist"`、`electronVersion: "39.2.0"`）、`@electron/packager`、`electron-forge` 与 `@electron/fuses`。
3. **下载镜像（`@electron/get`）或直接替换已安装应用 exe**：
   ```sh
   ELECTRON_MIRROR=https://github.com/Quorafind/verve/releases/download/
   ELECTRON_CUSTOM_DIR=electron-v{{ version }}
   ```
   替换现有已安装桌面应用（如 Obsidian）的安全操作步骤见 [docs/electron/replace-installed-app.md](docs/electron/replace-installed-app.md)。

## 开箱即用的常见场景自测包

桌面应用和命令行示例位于 [`examples/showcase/`](examples/showcase/README.zh-CN.md)。部分版本也提供 `verve-showcase-pack.zip` 下载。

- **Electron `.asar` 自测包**包含实时 IPC 测速、支持明暗主题的任务面板、2,000 行列表滚动测试、支持中日韩文字和表情的 Markdown 编辑器，以及在已安装应用的副本上测试 Verve 的脚本。
- **Node.js 替代自测套装**：原生 `http` + `fetch` REST 服务、零配置 `.ts`/`.mts`/`.cts` 互操作、`stream` + `zlib` + `crypto` 管道、默认零信任权限沙盒演示，以及一键对比本机 `node` 的基准测试脚本。

```sh
# 本地一键构建全套 .asar 自测包
node examples/showcase/build-packs.mjs --out dist-showcase

# 一键跑通全部 Node.js 替代场景
verve run -A examples/showcase/node/run-all.mjs target/release/verve

# 一键自动化验收全部 Electron .asar 场景
node examples/showcase/electron/run-all.mjs target/release/electron dist-showcase/electron-asar
```

## 在 Rust 中嵌入运行时

Rust 程序可通过 `verve::Runtime` 直接执行 JavaScript，也可以通过 `verve::isolate` 在专用线程中运行脚本，并使用 `Isolate::interrupt` 中断执行。依赖配置见[英文示例](README.md#embedding-verve-in-rust)。

## 构建命令行工具和桌面运行时

```sh
# 构建独立 Node.js / TypeScript CLI（含 JIT v2）
cargo build --locked --release -p verve --bin verve --features jit

# 构建单文件 Electron 39 替代运行时（默认独立文档渲染进程，命令显式启用 JIT v2）
cargo build --locked --release -p verve-gpui --bin electron --features jit

# 回退选项：进程内单进程线程版 Electron
cargo build --locked --release -p verve-gpui --bin electron --no-default-features --features jit

# 为独立渲染进程额外启用网页直编
cargo build --locked --release -p verve-gpui --bin electron --features jit,oxc-direct

# 运行测试套件
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

### 仓库结构

```text
crates/
  verve/                   Verve 核心运行时与 `verve` CLI（Node 22 + Web API、oxc TS、npm 安装器）
  boa/                     Verve 独立内置 JS 引擎工作区（JIT v2 T0/T1/T2、boa_heap Immix GC、boa_regex R2 JIT）
  taffy/                   verve-layout 使用的本地块级、弹性盒、网格和浮动布局算法（MIT）
  verve-dom/               无头 DOM、CSS 层叠、Canvas 2D（tiny-skia）与可选 WebGL/WebGPU
  verve-gpu/               基于 wgpu 的跨平台 WebGPU 与 WebGL 1/2 引擎
  verve-layout/            盒模型布局引擎（taffy）、行内/CJK 排版与 DisplayList
  verve-page/              无 Electron 依赖的公共页面桥接层（布局桥接、图片解码、HTML5 媒体/MSE）
  verve-webview/           公共网页绘制和可嵌入的 GPUI WebView 组件
  verve-browser/           独立多标签沙盒浏览器（`verve-browser`、`verve-browser-rune`、`verve-wpt`）
  verve-napi/              Node-API（N-API v10）`.node` 原生插件宿主
  verve-asar/              .asar 归档读取器、完整性校验与 VFS 覆盖层
  verve-electron/          Electron 39 API、Hub、主/渲染器 Isolate 与无头验收壳
  verve-gpui/              GPUI 窗口壳、DisplayList 绘制器、原生菜单/托盘与 `electron` 二进制
  verve-electron-npm/      @verve/electron npm 包模板与发行/.asar 打包脚本
examples/showcase/         开箱即用的 Electron（.asar）与 Node.js CLI 常见场景自测包
docs/                      用户指南、兼容矩阵、JIT 与架构文档
```

## 浏览器、桌面应用与命令行工具基准

> 以下数据仅适用于表中列出的版本。Browser 0.2.4 和 Electron 39.2.0-verve.8 的性能需单独复测。

下方依次列出 **Verve Browser v0.2.0**（默认独立渲染进程 + JIT v2）、**Verve Electron** 桌面应用与 **Verve CLI** 对比 Node.js 的实测数据。完整采样口径、单进程对照与跨进程成本分析见[浏览器基准指南](scripts/browser-bench/README.md)与[独立渲染进程资源实测](docs/renderer-process-performance.zh-CN.md)。

### Verve Browser v0.2.0 与引擎实测（Windows x64，Ryzen 9 7950X，JIT v2 + `renderer-process`）

| 指标 / 场景 | 实测结果 | 说明 |
|---|---:|---|
| 发行版 `verve-browser.exe`（GPUI，win32-x64） | **54.74 MiB** | Rust 1.99.0 标准发布（`opt-level="s"`），JIT v2 + `renderer-process` |
| 发行版 `verve-browser-rune.exe`（Rune，win32-x64） | **77.88 MiB** | 独立 Rune 前端，JIT v2 + `renderer-process` |
| 无窗口最小网页内核（`small` 配置，win32-x64） | **18.20 MiB**（ZIP **7.10 MiB**） | HTTP(S) + HTML/CSS + JS + 布局（含 PNG 光栅化 **20.15 MiB** / ZIP **7.98 MiB**） |
| GitHub 公开首页 — 首次访问（3 轮中位数） | 提交 **1,087 ms** / 首段文字 **2,637 ms** / 加载 **5,554 ms** | 标准 `opt-level="s"` 发行包，1280×800，网页字体，每轮 3 进程（`opt-level=3` 配对测试 load **4,730 ms**） |
| GitHub 公开首页 — 同进程重复访问（3 轮中位数） | 提交 **333 ms** / 首段文字 **832 ms** / 加载 **1,984 ms** | 整树峰值提交中位数 **518.62 MiB**（`opt-level=3` 配对测试 load **1,718 ms**） |
| 离线 GitHub DOM/CSS 套件（13/13 全量对照通过） | 改宽 **11.16 ms** / 改高 **2.80 ms** / 跨断点 **20.74 ms** / 切类名 **0.23 ms** | 0 次整树重建；标准 `opt-level="s"` 发行包 |
| 4 标签 GPUI 桌面窗口（独立进程 vs 单进程） | 静置提交 **−23 至 −33 MiB** / 峰值提交 **−29 至 −44 MiB** | 提供崩溃隔离并降低桌面窗口提交量；跨进程启停与复访仍有额外 CPU 开销 |
| 离线 JS 框架更新（Boa T2 JIT，AB/BA 配对） | **React −34.5%**（`140.31 → 91.86 ms`）/ **Hydrate −19.7%–−34.8%** / **Vue −7.6%–−9.1%** | T2 打通 `for...in`、严格模式只读 `arguments` 与 `hasOwnProperty` |

### Verve Electron 体积与单进程基线实测（Windows x64 对比 Electron 39.8.10）

> 说明：`electron v39.2.0-verve.5` 默认已启用独立文档渲染进程（Windows x64 单文件 **50.89 MiB**，比 Electron 39.8.10 轻 **6.4 倍**）。下方 Obsidian 1.9.14、多 `.asar` 冷启动及进程内线程 IPC 延迟为早期**单进程线程模式**历史基线（Rust 1.95），与独立进程模式分开记录、不混用。

| 指标 | Verve Electron | Electron 39.8.10 | 优势 |
|---|---:|---:|---|
| 纯运行时体积 | **50.89 MiB**（v39.2.0-verve.5 独立进程）/ **44.79 MiB**（v2 线程版） | 325.63 MiB（74 个文件） | **轻 6.4×–7.3×** |
| Obsidian 1.9.14 整包体积 | **65.80 MiB** | 353.06 MiB | **轻 5.4 倍（−81.4%）** |
| Obsidian 1.9.14 启动到笔记就绪（5 轮中位数） | **561 ms**（最快 545 ms） | 668 ms | **快 16.0%** |
| Obsidian 1.9.14 空闲内存 | **249.6 MiB** | 436.9 MiB | **省 43% 内存** |
| 单窗口 `ipcRenderer.invoke` p50 延迟 | **0.070 ms** | ~0.1 ms | **进程内线程通信** |
| 2,000 行大列表滚轮滚动 | **60 fps（0 掉帧）** | 60 fps（0 掉帧） | **满帧流畅** |

### 多类 `.asar` 应用冷启动实测（启动到页面就绪）

| `.asar` 测试应用 | Verve Electron | Electron 39.8.10 | 提速 |
|---|---:|---:|---|
| 极简启动器（`src.asar`） | **95 ms** | 446 ms | **快 4.7 倍** |
| Quick Start（`quick-start.asar`） | **365 ms** | 504 ms | **−27.6%** |
| React + Vite SPA（`react-vite.asar`） | **367 ms** | 532 ms | **−31.0%** |
| 中日韩/Emoji/SVG/异步 I/O 综合压测 | **378 ms** | 542 ms | **−30.3%** |
| 2,000 行大 DOM 列表（`list2000.asar`） | **502 ms** | 558 ms | **−10.0%** |

### Verve CLI（`v0.2.1`，JIT v2）对比 Node.js `v22.21.1`（V8）

测试环境：Windows 10 x64（Ryzen 9 7950X，Rust 1.95，5 轮中位数，完整记录见 [docs/electron/perf-js.md](docs/electron/perf-js.md)）：

#### P60 JS 吞吐基准套件（**8/14 项全面超越 Node.js v22.21.1**）

| 基准项 | Node.js v22 (V8) | Verve v0.2.1 (JIT v2) | Verve / Node |
|---|---:|---:|---:|
| `oo`（100 万次方法调用） | 2.1 ms | **1.0 ms** | **0.48×（快 2.1 倍）** |
| `sort`（100 万数字排序） | 166.0 ms | **86.9 ms** | **0.52×（快 1.9 倍）** |
| `regex`（5 千行正则匹配） | 1.3 ms | **0.8 ms** | **0.62×（快 1.6 倍）** |
| `closure`（100 万次 map/filter/reduce） | 18.5 ms | **15.7 ms** | **0.85×（快 1.2 倍）** |
| `json`（5.4 MB 解析/序列化） | 124.6 ms | **107.2 ms** | **0.86×（快 1.2 倍）** |
| `tokenize`（200 KB 粘性正则词法） | 2.9 ms | **2.5 ms** | **0.86×（快 1.2 倍）** |
| `fib`（`fib(30)`） | 5.2 ms | **4.5 ms** | **0.87×（快 1.2 倍）** |
| `mapset`（2 万次 Map/Set 读写删） | 3.2 ms | **3.1 ms** | **0.97×（反超）** |
| `splitjoin`（2 万段切分与拼接） | 2.2 ms | 2.4 ms | 1.09× |
| `vdom`（2 千节点 diff × 5） | 2.8 ms | 3.2 ms | 1.14× |
| `typed`（100 万 × 5 TypedArray） | 4.3 ms | 5.3 ms | 1.23× |
| `alloc`（30 万对象分配） | 8.9 ms | 12.6 ms | 1.42× |
| `concat`（2 万次字符串拼接） | 0.4 ms | 0.6 ms | 1.50× |
| `template`（千行模板渲染） | 0.1 ms | 0.3 ms | 3.00× |

#### Showcase、Classic 经典基准与运行时维度对比

| 维度 / 基准 | Node.js v22.21.1 (V8) | Verve v0.2.1 (JIT v2) | 对比结论 |
|---|---:|---:|---|
| 进程冷启动（`-e 1+1`，Showcase） | 101.11 ms | **32.70 ms** | **冷启动快 3.1 倍** |
| Showcase Crypto+Gzip（256 KiB 原生） | 1.93 ms | **0.71 ms** | **快 2.7 倍** |
| Showcase RSS 驻留内存 | 53.3 MiB | **29.6 MiB** | **省内存 44.5%** |
| Classic `splay` / `navierstokes` / `raytrace` | 11.8 / 3.9 / 5.1 ms | **8.7** / 4.5 / 19.6 ms | **`splay` 快 1.36 倍**；1.15× / 3.84× |
| Classic `richards` / `deltablue` | 10.1 / 5.7 ms | 42.5 / 50.0 ms | V8 的 4.21× / 8.77× |
| 发行体积（win32-x64） | ~80+ MiB（含 npm） | **32.81 MiB**（单文件） | **单可执行文件、零 C++ 运行时** |
| 原生 TypeScript（`.ts/.mts/.cts`） | 需实验开关 | **零配置原生内置（`oxc`）** | 原地擦除 + 自动转译兜底 |
| 依赖安装与安全沙盒 | 依赖外部 `npm`、默认放行 | **内置 `verve install`、默认零信任** | 绝不执行 `postinstall` 脚本 |
| `test262` JIT 差分回归（`t0` vs `t2-eager`） | — | **47,536 / 47,536（0 差异 / 0 panic）** | 覆盖全部 `language` 与 `built-ins` |

> 说明：当前 JIT v2 机器码后端覆盖 `x86_64`，`aarch64` 自动安全回退至 T0 解释器。

## 已知限制（v0.2.1 / v39.2.0-verve.5 / browser v0.2.0）

- **JIT v2 的 AArch64 后端**：T1/T2 原生代码生成目前覆盖 `x86_64`；`aarch64` 构建会自动安全运行在 T0 解释器模式。
- **Chromium 专有特性**：WebRTC、`printToPDF`、`desktopCapturer`、`<webview>`、Widevine/DRM 以及 Chrome DevTools 协议不在支持范围内（`WebGL 1/2` 与 `WebGPU` 已在 `verve-browser` 默认启用，亦可通过 `verve-dom` 的 `gpu` feature 按需开启；性能剖析请用 `VERVE_TRACE_STARTUP` 与 `VERVE_JS_PROFILE`，见 [docs/electron/perf.md](docs/electron/perf.md)）。
- **带密码私钥 PEM / `.pfx` 证书包**：`node:crypto` 与 WebCrypto 已支持对称（AES/HMAC/PBKDF2/HKDF/scrypt）与非对称（RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519、X.509 证书公钥提取）全套算法；加密私钥口令（passphrase）与 `.pfx` 容器暂未支持。

完整真实应用兼容性记录见 [docs/electron/compat.md](docs/electron/compat.md)。

---

## 参与贡献与开源协议

欢迎提交 Issue、真实应用兼容性反馈与 Pull Request！请参阅 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [SECURITY.md](SECURITY.md)。

采用 **[MIT](LICENSE-MIT)** 或 **[Apache-2.0](LICENSE-APACHE)** 双重许可，任选其一。

## 友情链接

- [LINUX DO](https://linux.do/)
