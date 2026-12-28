# Verve

**Verve 是一款从零开始用 Rust 构建的 GPU 加速浏览器。**

Verve 的引擎负责加载网页、执行 JavaScript、完成排版并将页面绘制到原生窗口，不依赖 Chromium 或 V8。同一套 Rust 引擎也为 JavaScript / TypeScript 命令行工具、嵌入式网页视图和桌面应用提供基础。

[官网](https://verve.rs/) · [在线实验室](https://verve.rs/#sandbox) · [下载浏览器 v0.1.5](https://github.com/Quorafind/verve/releases/tag/browser-v0.1.5)

[English README](README.md) · [CLI 使用指南](docs/verve-cli.md) · [常见场景自测包](examples/showcase/README.zh-CN.md) · [文档总目录](docs/README.md) · [更新日志](CHANGELOG.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Browser CI Rust 1.98](https://img.shields.io/badge/browser%20CI-Rust%201.98-orange.svg)](.github/workflows/browser-release.yml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

## 体验 Verve 浏览器

浏览器 v0.1.5 使用 GPUI 桌面界面。下载适合 Windows、macOS 或 Linux 的 x64 或 arm64 压缩包，解压后运行 `verve-browser.exe` 或 `./verve-browser`。也可以打开在线实验室，直接编辑 HTML、CSS 和 JavaScript。

将 `verve-browser` 加入 PATH 后，可以打开网站或离线截取内置起始页。

```sh
verve-browser https://verve.rs
verve-browser --check verve://start --screenshot start.png
```

每个标签页都在独立的环境中执行 JavaScript。`verve-net` 获取资源，`verve-dom` 构建 DOM 并计算样式，`verve-layout` 负责排版，`verve-webview` 将页面绘制到 GPUI 窗口。浏览器支持 HTML5 媒体、MSE、WebGL 1/2 和 WebGPU，可休眠或释放后台标签页。

**网页兼容性**仍在完善。部分网站的布局、脚本和视频播放可能与其他浏览器不同。v0.1.5 不支持 WebRTC、Widevine DRM 和 Chrome 扩展。

**开发进展**　开发分支引入了实验性 Rune 界面。Rune 和 GPUI 共享 GPU 合成与视频直出代码。这些改动未包含在 v0.1.5 中。

## 共享引擎的工具与应用

### JavaScript / TypeScript 命令行工具 `verve`

`verve` 复用浏览器的 JavaScript 引擎，可用单个可执行文件运行脚本、服务和开发工具。

- **原生 Node 22 + Web API**：支持 CommonJS 与 ESM 双向互操作（`exports`/`imports`、条件导出、`require(esm)`）、Node-API（N-API v10）`.node` 原生插件，完整内置 `fs`、`path`、`os`、`crypto`（摘要、HMAC、PBKDF2/HKDF/scrypt、AES、RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519）、`zlib`（gzip/deflate/brotli）、`stream`、`buffer`、`http`/`https`、`tls`（rustls）、`net`、`dgram`、`dns`、`child_process`、`worker_threads`、`vm`、`util`、`assert`、`async_hooks`、`readline`，以及 `fetch`、`WebSocket`、Web Streams、WebCrypto、`URL`/`URLPattern`、`Origin`、`MessageChannel`/`BroadcastChannel`、`Blob`/`File`、`Intl`、`WebAssembly`（wasmi）与 `indexedDB`。
- **零配置运行 TypeScript**：直接运行 `.ts`、`.mts`、`.cts`（基于 `oxc` 原地类型擦除，遇到 `enum` / 构造参数属性自动降级转译）。
- **内置包安装器（`verve install`）**：不依赖 Node 或 npm，直接解析 `package.json` 与 `package-lock.json`（v3）、校验 SHA-512 完整性并安装 `node_modules`，且绝不执行不可信的 `postinstall` 脚本。
- **默认零信任权限沙盒**：默认拦截未授权的磁盘读写、联网与子进程调用（抛 `ERR_ACCESS_DENIED`），同时兼容 Deno 风格参数（`--allow-read`、`--allow-write`、`--allow-net`、`--allow-run`、`-A`）与 Node 风格参数（`--permission`、`--allow-fs-read`、`--allow-fs-write`）。
- **默认持久化代码缓存**：重复运行脚本自动命中本地字节码缓存。

### 桌面应用运行时 `electron`（`@verve/electron`）

桌面应用复用浏览器的 DOM、布局和绘制代码。运行时支持部分 Electron 39.2.0 API，包括 `app`、`BrowserWindow`、`webContents`、`webFrameMain`、`ipcMain`/`ipcRenderer`、`contextBridge`、`preload`、`protocol`、`session`、`net`、`dialog`、`Menu`、`Tray`、`clipboard`、`shell`、`screen`、`nativeTheme`、`nativeImage`、`safeStorage`、`globalShortcut`、`Notification`、`utilityProcess`、Electron Fuses 与 `.asar` 完整性校验。

## 桌面应用与 CLI 基准

以下数据分别衡量桌面应用和命令行工具的表现，不代表浏览器的网页加载或渲染性能。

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

#### P60 JS 吞吐基准套件（**8/14 项快于 Node.js v22.21.1**）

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

### 使用 `verve`（JavaScript / TypeScript CLI）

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
2. **在现有 Electron 项目中用 npm 别名接入**：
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

- **Electron `.asar` 自测套装**：Quick Start + 实时 IPC 测速、深浅主题 SPA 任务面板、2,000 行大列表滚动帧率 HUD、中日韩/Emoji Markdown 异步文件编辑器，以及沙盒副本替换脚本。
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

浏览器发布流程使用 **Rust 1.98**（Linux 还需安装 GPUI 系统开发库：`libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev pkg-config`）：

```sh
# 构建独立 Node.js / TypeScript CLI（含 JIT v2）
cargo build --locked --release --bin verve --features jit

# 构建单文件 Electron 39 替代运行时（含 JIT v2）
cargo build --locked --release -p verve-gpui --bin electron --features jit

# 构建独立纯 Rust 多标签浏览器（含 JIT v2）
cargo build --locked --release -p verve-browser --bin verve-browser --features jit

# 运行测试套件
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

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

## 已知限制（v0.2.1 / v39.2.0-verve.4 / browser v0.1.5）

- **JIT v2 的 AArch64 后端**：T1/T2 原生代码生成目前覆盖 `x86_64`；`aarch64` 构建会自动安全运行在 T0 解释器模式。
- **Chromium 专有特性**：WebRTC、`printToPDF`、`desktopCapturer`、Chrome 扩展、`<webview>`、Widevine/DRM 以及 Chrome DevTools 协议不在支持范围内（`WebGL 1/2` 与 `WebGPU` 已在 `verve-browser` 默认启用，亦可通过 `verve-dom` 的 `gpu` feature 按需开启；性能剖析请用 `VERVE_TRACE_STARTUP` 与 `VERVE_JS_PROFILE`，见 [docs/electron/perf.md](docs/electron/perf.md)）。
- **带密码私钥 PEM / `.pfx` 证书包**：`node:crypto` 与 WebCrypto 已支持对称（AES/HMAC/PBKDF2/HKDF/scrypt）与非对称（RSA、ECDSA/ECDH P-256/P-384、Ed25519、X25519、X.509 证书公钥提取）全套算法；加密私钥口令（passphrase）与 `.pfx` 容器暂未支持。

完整真实应用兼容性记录见 [docs/electron/compat.md](docs/electron/compat.md)。

---

## 参与贡献与开源协议

欢迎提交 Issue、真实应用兼容性反馈与 Pull Request！请参阅 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [SECURITY.md](SECURITY.md)。

采用 **[MIT](LICENSE-MIT)** 或 **[Apache-2.0](LICENSE-APACHE)** 双重许可，任选其一。
