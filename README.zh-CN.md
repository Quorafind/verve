# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/verve-icons/verve-bw-mark-white.svg"><img src="assets/verve-icons/verve-bw-mark-black.svg" width="38" height="38" align="middle" alt=""></picture> Verve

**基于纯 Rust 打造的轻量级 JavaScript / TypeScript 运行时 —— 同时提供独立的 Node.js 替代 CLI（`verve`）、单文件零 Chromium 的 Electron 39 替代运行时（`electron`），以及独立多标签浏览器（`verve-browser`）。**

[English README](README.md) · [CLI 使用指南](docs/verve-cli.md) · [常见场景自测包](examples/showcase/README.zh-CN.md) · [文档总目录](docs/README.md) · [更新日志](CHANGELOG.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust 1.95](https://img.shields.io/badge/rust-1.95-orange.svg)](Cargo.toml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

---

## 为什么选择 Verve？

传统 JavaScript 服务端与桌面端方案动辄引入数百 MB 的 C++ 运行时与整套 Chromium。Verve 用 **Rust** 重构了整条核心技术栈（无 Chromium、无 V8/libuv/OpenSSL/Skia C++、零 JS 垫片，仅底层调用系统窗口/GPU FFI 及 `ring` 密码学原语）：

- **零 JS 垫片**：全部 Node.js 模块、Web API、DOM 节点、CSS 层叠引擎、布局引擎与 Electron API 均为 Rust 原生实现，运行在 Verve 独立演进的内置 Rust JS 引擎（`boa/*`）之上，内置三层 **JIT v2**（T0 解释器 + `boa_masm` T1 模板 JIT + `boa_mir`/Cranelift T2 SSA 优化编译器）、自研 Immix 分代移动 GC（`boa_heap`）与持久化字节码代码缓存。
- **零 Chromium**：桌面端应用由 `verve-dom`（DOM + CSS 层叠）→ `verve-layout`（Taffy + 渲染线程行内/CJK 排版）→ [GPUI](https://www.gpui.rs/) GPU 硬件加速绘制完成。
- **单进程多线程 Isolate 架构**：Electron 主进程与每个渲染页面各自运行在独立的 Rust 线程（`verve::isolate`）中，拥有独立堆内存、崩溃隔离与结构化克隆线程间 IPC，大幅降低内存占用与通信延迟。

---

## 三大产品线一览

### 1. `verve` —— 轻量级 Node.js / TypeScript 替代运行时

单文件 Rust 可执行程序（冷启动 ~32.7 ms vs Node.js ~101.1 ms），开箱即可安全运行现代 JS / TS 脚本与服务：

- **原生 Node 22 + Web API**：支持 CommonJS 与 ESM 双向互操作（`exports`/`imports`、条件导出、`require(esm)`）、Node-API（N-API v10）`.node` 原生插件，完整内置 `fs`、`path`、`os`、`crypto`（摘要、HMAC、PBKDF2/HKDF/scrypt、AES、RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519）、`zlib`（gzip/deflate/brotli）、`stream`、`buffer`、`http`/`https`、`tls`（rustls）、`net`、`dgram`、`dns`、`child_process`、`worker_threads`、`vm`、`util`、`assert`、`async_hooks`、`readline`，以及 `fetch`、`WebSocket`、Web Streams、WebCrypto、`URL`/`URLPattern`、`Origin`、`MessageChannel`/`BroadcastChannel`、`Blob`/`File`、`Intl`、`WebAssembly`（wasmi）与 `indexedDB`。
- **零配置运行 TypeScript**：直接运行 `.ts`、`.mts`、`.cts`（基于 `oxc` 原地类型擦除，遇到 `enum` / 构造参数属性自动降级转译）。
- **内置包安装器（`verve install`）**：不依赖 Node 或 npm，直接解析 `package.json` 与 `package-lock.json`（v3）、校验 SHA-512 完整性并安装 `node_modules`，且绝不执行不可信的 `postinstall` 脚本。
- **默认零信任权限沙盒**：默认拦截未授权的磁盘读写、联网与子进程调用（抛 `ERR_ACCESS_DENIED`），同时兼容 Deno 风格参数（`--allow-read`、`--allow-write`、`--allow-net`、`--allow-run`、`-A`）与 Node 风格参数（`--permission`、`--allow-fs-read`、`--allow-fs-write`）。
- **默认持久化代码缓存**：重复运行脚本自动命中本地字节码缓存。

### 2. `electron`（`@verve/electron`）—— 可直接替换的 Electron 39 运行时

单文件轻量可执行程序（含 JIT v2 与 N-API v10），对齐 Electron 39.2.0 API（`app`、`BrowserWindow`、`webContents`、`webFrameMain`、`ipcMain`/`ipcRenderer`、`contextBridge`、`preload`、`protocol`、`session`、`net`、`dialog`、`Menu`、`Tray`、`clipboard`、`shell`、`screen`、`nativeTheme`、`nativeImage`、`safeStorage`、`globalShortcut`、`Notification`、`utilityProcess`、Electron Fuses 与 `.asar` 完整性校验）。

### 3. `verve-browser` —— 独立纯 Rust 多标签浏览器

浏览器 v0.2.0 在 SVG 延迟重绘时保留当前滚动位置，跟踪跨 SVG 的渐变引用，并在子内容跨越视口边缘时复用符合条件的圆角卡片。

零 Electron、零 Chromium 的独立多标签桌面浏览器，直接构建于 `verve`（默认开启 JIT v2 并收紧每标签页代码预算，支持 `--jitless`）、`verve-dom`、`verve-layout`、`verve-page`、`verve-webview`、`verve-gpu`（WebGL 1/2 与 WebGPU）与 GPUI 之上，提供每标签页零信任 Isolate 沙盒、HTML5 媒体/MSE、后台休眠/丢弃与无头 `--check` / `--screenshot` 验证模式。

---

## 实测对比数据

测试环境：Windows 10 x64（Ryzen 9 7950X，Rust 1.95，strip + LTO release 构建，开启 Cranelift JIT），对比官方 **Electron 39.8.10**：

### 体积与真实大型应用（Obsidian 1.9.14）实测（v0.1.0 基线）

| 指标 | Verve Electron | Electron 39.8.10 | 优势 |
|---|---:|---:|---|
| 纯运行时体积 | **38.37 MiB**（v0.1.0）/ **44.79 MiB**（v2 含 JIT v2 + N-API） | 325.63 MiB（74 个文件） | **轻 7.3×–8.5×** |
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

---

## 快速上手

### 使用 `verve`（Node.js / TypeScript 替代）

前往 [GitHub Releases](https://github.com/Quorafind/verve/releases) 下载对应平台的预编译包，或从源码编译：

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

### 使用 Verve `electron`（三种接入路径）

1. **直接运行 `.asar`（最快体验方式）**：
   ```sh
   ./electron path/to/app.asar
   # 或者直接双击打开 electron.exe，把任意 .asar 文件拖进窗口即可启动。
   ```
2. **在现有 Electron 项目中用 npm 别名无痛替换**：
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

---

## 开箱即用的常见场景自测包

仓库 [`examples/showcase/`](examples/showcase/README.zh-CN.md)（以及每次 GitHub Release 附带的 `verve-showcase-pack.zip`）内置全套零依赖自测包：

- **Electron `.asar` 自测套装**：Quick Start + 实时 IPC 测速、深浅主题 SPA 任务面板、2,000 行大列表滚动帧率 HUD、中日韩/Emoji Markdown 异步文件编辑器，以及零风险沙盒副本替换脚本。
- **Node.js 替代自测套装**：原生 `http` + `fetch` REST 服务、零配置 `.ts`/`.mts`/`.cts` 互操作、`stream` + `zlib` + `crypto` 管道、默认零信任权限沙盒演示，以及一键对比本机 `node` 的基准测试脚本。

```sh
# 本地一键构建全套 .asar 自测包
node examples/showcase/build-packs.mjs --out dist-showcase

# 一键跑通全部 Node.js 替代场景
verve run -A examples/showcase/node/run-all.mjs target/release/verve

# 一键自动化验收全部 Electron .asar 场景
node examples/showcase/electron/run-all.mjs target/release/electron dist-showcase/electron-asar
```

---

## 从源码构建

需要 **Rust 1.95**（Linux 还需安装 GPUI 系统开发库：`libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev pkg-config`）：

```sh
# 构建独立 Node.js / TypeScript CLI（含 JIT v2）
cargo build --locked --release --bin verve --features jit

# 构建单文件 Electron 39 替代运行时（含 JIT v2）
cargo build --locked --release -p verve-gpui --bin electron --features jit

# 构建独立纯 Rust 多标签浏览器（含 JIT v2）
cargo build --locked --release -p verve-browser --bin verve-browser --features jit

# Rune 整窗离线截图与独立优化构建（CI 使用 Rust 1.99.1）
cargo browser-window --demo --cpu --snap target/window.png
cargo browser-rune

# 运行测试套件
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

默认桌面前端仍为 GPUI。共享交互层、Rune 实验范围及无窗口交互测试见
[浏览器 GUI 接入指南](docs/browser-gui.zh-CN.md)。

### 仓库结构

```text
src/                       Verve 核心运行时与 `verve` CLI（Node 22 + Web API、oxc TS、npm 安装器）
boa/                       Verve 独立内置 JS 引擎工作区（JIT v2 T0/T1/T2、boa_heap Immix GC、boa_regex R2 JIT）
crates/
  verve-dom/               无头 DOM、CSS 层叠、Canvas 2D（tiny-skia）与可选 WebGL/WebGPU
  verve-gpu/               基于 wgpu 的跨平台 WebGPU 与 WebGL 1/2 引擎
  verve-layout/            盒模型布局引擎（taffy）、行内/CJK 排版与 DisplayList
  verve-page/              无 Electron 依赖的公共页面桥接层（布局桥接、图片解码、HTML5 媒体/MSE）
  verve-webview/           可嵌入的 GPUI WebView 组件
  verve-browser/           独立多标签沙盒浏览器（`verve-browser`、`verve-wpt`）
  verve-napi/              Node-API（N-API v10）`.node` 原生插件宿主
  verve-asar/              .asar 归档读取器、完整性校验与 VFS 覆盖层
  verve-electron/          Electron 39 API、Hub、主/渲染器 Isolate 与无头验收壳
  verve-gpui/              GPUI 窗口壳、DisplayList 绘制器、原生菜单/托盘与 `electron` 二进制
  verve-electron-npm/      @verve/electron npm 包模板与发行/.asar 打包脚本
examples/showcase/         开箱即用的 Electron（.asar）与 Node.js CLI 常见场景自测包
docs/                      用户指南、兼容矩阵、JIT 与架构文档
```

---

## 已知限制（v0.2.1 / v39.2.0-verve.4 / browser v0.2.0）

- **JIT v2 的 AArch64 后端**：T1/T2 原生代码生成目前覆盖 `x86_64`；`aarch64` 构建会自动安全运行在 T0 解释器模式。
- **Chromium 专有特性**：WebRTC、`printToPDF`、`desktopCapturer`、Chrome 扩展、`<webview>`、Widevine/DRM 以及 Chrome DevTools 协议不在支持范围内（`WebGL 1/2` 与 `WebGPU` 已在 `verve-browser` 默认启用，亦可通过 `verve-dom` 的 `gpu` feature 按需开启；性能剖析请用 `VERVE_TRACE_STARTUP` 与 `VERVE_JS_PROFILE`，见 [docs/electron/perf.md](docs/electron/perf.md)）。
- **带密码私钥 PEM / `.pfx` 证书包**：`node:crypto` 与 WebCrypto 已支持对称（AES/HMAC/PBKDF2/HKDF/scrypt）与非对称（RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519、X.509 证书公钥提取）全套算法；加密私钥口令（passphrase）与 `.pfx` 容器暂未支持。

完整真实应用兼容性记录见 [docs/electron/compat.md](docs/electron/compat.md)。

---

## 参与贡献与开源协议

欢迎提交 Issue、真实应用兼容性反馈与 Pull Request！请参阅 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [SECURITY.md](SECURITY.md)。

采用 **[MIT](LICENSE-MIT)** 或 **[Apache-2.0](LICENSE-APACHE)** 双重许可，任选其一。
