# Building and embedding Verve · 构建与嵌入

[README](../README.md) · [中文首页](../README.zh-CN.md) · [Browser](#browser) · [CLI and Electron](#cli-and-electron) · [Tests](#tests) · [Showcase](#showcase) · [Embedding](#embedding) · [Architecture](#architecture) · [Repository](#repository)

Run commands from the repository root. Release workflows use Rust 1.99.1. On Linux, install the [system packages used by CI](https://github.com/Quorafind/verve/blob/main/.github/workflows/browser-release.yml). On Windows, append `.exe` to executable paths.

在仓库根目录运行命令。发布流程使用 Rust 1.99.1。Linux 先安装 [CI 所用系统依赖](https://github.com/Quorafind/verve/blob/main/.github/workflows/browser-release.yml)。Windows 的可执行文件路径加上 `.exe`。

## Browser

Build the standard browser with JIT and launch Rune.

构建启用 JIT 的标准浏览器，启动默认 Rune 窗口。

```sh
cargo build --locked --release -p verve-browser --bin verve-browser --features jit
./target/release/verve-browser https://verve.rs
```

The default [renderer model](https://github.com/Quorafind/verve/blob/main/docs/renderer-process.zh-CN.md) gives each loaded external document its own process. After a renderer exits, reload the tab to keep its history.

默认每个外部文档使用[独立渲染进程](https://github.com/Quorafind/verve/blob/main/docs/renderer-process.zh-CN.md)。渲染进程异常退出后，重新加载标签页可保留历史记录。

| Developer task · 开发任务 | Command · 命令 |
|---|---|
| Capture an offline Rune window · 离线截取 Rune 整窗 | `cargo browser-window --demo --cpu --snap target/window.png` |
| Build the standalone Rune target · 单独构建 `verve-browser-rune` | `cargo browser-rune` |
| Customize layout · 调整面板布局 | **Ctrl+Shift+U** / macOS **⌘⇧U** |

[GUI and window tests · 窗口测试](https://github.com/Quorafind/verve/blob/main/docs/browser-gui.zh-CN.md) · [Feedback reports · 性能反馈](browser-feedback.md)

## CLI and Electron

Build the JavaScript/TypeScript CLI and Electron 39 runtime with JIT v2. Electron defaults to per-document renderer processes.

构建启用 JIT v2 的 JavaScript/TypeScript 命令行工具和 Electron 39 运行时。Electron 默认每个文档使用独立渲染进程。

```sh
cargo build --locked --release -p verve --bin verve --features jit
cargo build --locked --release -p verve-gpui --bin electron --features jit
```

Optional builds share the same output path. Choose one for each test.

可选构建共用同一输出路径，每次测试选择其中一种。

```sh
# In-process renderer threads · 进程内渲染线程
cargo build --locked --release -p verve-gpui --bin electron --no-default-features --features jit

# Direct compilation for eligible pages · 独立渲染进程对符合条件的网页启用直编
cargo build --locked --release -p verve-gpui --bin electron --features jit,oxc-direct
```

Add `browser-components` to the Electron feature list to attach controls per window.

在 Electron 的特性列表中加入 `browser-components`，可按窗口挂载浏览器控件。

[Integration · 主进程接入](https://github.com/Quorafind/verve/blob/main/docs/browser-components.zh-CN.md) · [Offline demo · 离线演示](https://github.com/Quorafind/verve/blob/main/examples/showcase/electron/06-browser-components/README.md)

| Try it · 试用 | Command · 命令 |
|---|---|
| Run JavaScript or TypeScript · 运行脚本 | `verve run app.ts` |
| Install package dependencies · 安装项目依赖 | `verve install` |
| Open an ASAR application · 运行桌面应用 | `./target/release/electron path/to/app.asar` |
| Use the npm alias in a test project · 在测试项目中使用 npm 别名 | `npm i -D electron@npm:@verve/electron` then `npx electron .` |

[CLI APIs and permissions · 命令行与权限](https://github.com/Quorafind/verve/blob/main/docs/verve-cli.md) · [Packaging and mirrors · 打包与镜像](https://github.com/Quorafind/verve/blob/main/crates/verve-electron-npm/electron/README.md) · [Test a copy of an installed app · 用应用副本试用](https://github.com/Quorafind/verve/blob/main/docs/electron/replace-installed-app.md)

## Tests

Run the default workspace member (`verve`), Electron API and browser suites separately.

依次测试默认工作区成员 `verve`、Electron API 和浏览器。

```sh
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

## Showcase

Build both binaries above and install Node.js for the pack builder and Electron runner. Use `-A` only with trusted scripts.

先构建 CLI 与 Electron。打包和 Electron 测试脚本需要 Node.js。仅对可信脚本使用授予全部权限的 `-A`。

```sh
node examples/showcase/build-packs.mjs --out dist-showcase
./target/release/verve run -A examples/showcase/node/run-all.mjs ./target/release/verve
node examples/showcase/electron/run-all.mjs ./target/release/electron dist-showcase/electron-asar
```

| [Examples · 示例与自测包](https://github.com/Quorafind/verve/blob/main/examples/showcase/README.md) | Coverage · 场景 |
|---|---|
| Electron `.asar` | IPC, CSS dashboard, 2,000-row scrolling, CJK/emoji editor · IPC、主题面板、两千行滚动、中日韩文字与表情编辑 |
| CLI | HTTP, TypeScript modules, streams, compression, permissions, Node.js comparisons · HTTP、TS 模块、流与压缩、权限、Node.js 对比 |

## Embedding

Add the dependency to your Rust package and put the patches in the workspace root manifest. Use [`verve::Runtime`](https://github.com/Quorafind/verve/blob/main/crates/verve/src/lib.rs) directly or [`verve::isolate`](https://github.com/Quorafind/verve/blob/main/crates/verve/src/isolate.rs) for dedicated threads with panic containment and `Isolate::interrupt`.

将依赖添加到 Rust 包的 `Cargo.toml`，在工作区根清单中配置补丁。可直接使用 `verve::Runtime`，也可用 `verve::isolate` 在独立线程中隔离 panic，并通过 `Isolate::interrupt` 中断执行。

```toml
[dependencies]
verve = { git = "https://github.com/Quorafind/verve.git", branch = "main" }

[patch.crates-io]
boa_ast = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
boa_engine = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
boa_interner = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
boa_macros = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
boa_parser = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
boa_string = { git = "https://github.com/Quorafind/verve.git", branch = "main" }
```

## Architecture

The CLI, browser and Electron share [Bushtit](https://github.com/Quorafind/verve/tree/main/crates/boa/), with a bytecode interpreter, baseline JIT, Cranelift optimizing JIT, Immix generational GC and persistent bytecode cache.

CLI、浏览器和 Electron 共用 Bushtit 引擎，包含字节码解释器、基线 JIT、Cranelift 优化 JIT、Immix 分代垃圾回收和持久化字节码缓存。

| Stage · 阶段 | Implementation · 实现 |
|---|---|
| Load · 加载 | `verve-net` fetches resources. Each tab has its own isolate and JIT code budget. Use `--jitless` to disable JIT. / `verve-net` 获取资源。标签页各自隔离并限制 JIT 代码量，`--jitless` 可关闭 JIT。 |
| Layout · 布局 | `verve-dom` applies CSS. `verve-layout` combines Taffy and text shaping into a display list. / `verve-dom` 计算样式，`verve-layout` 结合 Taffy 和文字排版生成绘制清单。 |
| Paint · 绘制 | `verve-page` coordinates resources and HTML5 media/MSE. GPUI and Rune share `verve-webview` for GPU compositing and software fallback. / `verve-page` 协调资源与媒体。GPUI 和 Rune 共用 `verve-webview` 的 GPU 合成和软件回退。 |
| Graphics · 图形 | `verve-gpu` exposes WebGL 1/2 and WebGPU via wgpu. / `verve-gpu` 通过 wgpu 提供 WebGL 1/2 和 WebGPU。 |

The browser can suspend or discard background tabs to free memory.

浏览器可让后台标签页休眠或释放其内存。

### Compatibility · 兼容性

| Area · 范围 | Limits · 限制 |
|---|---|
| Native JIT · 原生代码生成 | T1/T2 targets x86_64. AArch64 uses the T0 interpreter. / T1/T2 面向 x86_64，AArch64 使用 T0 解释器。 |
| [Browser and Electron APIs](https://github.com/Quorafind/verve/blob/main/docs/electron/compat.md) | Known gaps include WebRTC, Widevine, the Chrome DevTools Protocol, `printToPDF`, `desktopCapturer` and `<webview>`. / 这些接口目前仍有兼容性限制。 |
| Key formats · 密钥格式 | Password-encrypted private-key PEM files and PKCS#12 bundles are unsupported in the runtime. / 运行时暂不支持带口令的 PEM 私钥或 PKCS#12 包。 |

## Repository

| Path · 路径 | Contents · 内容 |
|---|---|
| [crates/verve](https://github.com/Quorafind/verve/tree/main/crates/verve/) · [boa](https://github.com/Quorafind/verve/tree/main/crates/boa/) | Runtime, CLI and JavaScript engine · 运行时、命令行与引擎 |
| [verve-browser](https://github.com/Quorafind/verve/tree/main/crates/verve-browser/) | Browser shells and `verve-wpt` · 浏览器窗口和网页平台测试 |
| [verve-dom](https://github.com/Quorafind/verve/tree/main/crates/verve-dom/) · [verve-layout](https://github.com/Quorafind/verve/tree/main/crates/verve-layout/) · [taffy](https://github.com/Quorafind/verve/tree/main/crates/taffy/) | DOM, CSS, Canvas 2D, block/flex/grid/float layout · 文档、样式、画布与布局 |
| [verve-page](https://github.com/Quorafind/verve/tree/main/crates/verve-page/) · [verve-webview](https://github.com/Quorafind/verve/tree/main/crates/verve-webview/) · [verve-gpu](https://github.com/Quorafind/verve/tree/main/crates/verve-gpu/) | Page lifecycle, drawing and graphics · 页面生命周期、绘制与图形 |
| [verve-napi](https://github.com/Quorafind/verve/tree/main/crates/verve-napi/) · [verve-asar](https://github.com/Quorafind/verve/tree/main/crates/verve-asar/) | Node-API v10 addons, archive verification and virtual filesystem · 原生扩展、归档校验与虚拟文件系统 |
| [verve-electron](https://github.com/Quorafind/verve/tree/main/crates/verve-electron/) · [verve-gpui](https://github.com/Quorafind/verve/tree/main/crates/verve-gpui/) · [verve-electron-npm](https://github.com/Quorafind/verve/tree/main/crates/verve-electron-npm/) | Electron APIs, native windows and npm packaging · Electron 接口、原生窗口与 npm 打包 |
| [examples/showcase](https://github.com/Quorafind/verve/tree/main/examples/showcase/) · [docs](https://github.com/Quorafind/verve/tree/main/docs/) | Self-tests and guides · 自测示例与文档 |
