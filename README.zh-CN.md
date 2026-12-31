# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/verve-icons/verve-bw-mark-white.svg"><img src="assets/verve-icons/verve-bw-mark-black.svg" width="38" height="38" align="middle" alt=""></picture> Verve

**Verve 是用 Rust 从零构建的 GPU 加速浏览器。** 从执行 JavaScript、排版到画面合成，Verve 都使用自己的引擎，无需 Chromium 或 V8。

[**下载浏览器**](https://github.com/Quorafind/verve/releases?q=browser-v) · [在线体验](https://verve.rs/#sandbox) · [文档](https://github.com/Quorafind/verve/tree/main/docs) · [路线图（英文）](ROADMAP.md) · [更新日志](https://github.com/Quorafind/verve/blob/main/CHANGELOG.md) · [English](README.md)

## 快速上手

浏览器 **0.2.4** 默认使用 Rune。下载 Windows、macOS 或 Linux 对应的压缩包，解压后打开 Verve Browser。Windows 也提供在线和离线安装器。[安装指南](docs/browser-start.md#简体中文)

| 要做什么 | 怎么操作 |
|---|---|
| 检查网页 | 按 **F12**，在 **Elements** 查看 DOM 和样式，在 **Network** 查看请求 |
| 定位卡顿 | 打开 **F12 → Performance**，查看加载、输入和帧耗时 |
| [复制反馈报告](docs/browser-feedback.md) | 刷新前按 **Ctrl+Shift+P**，Mac 按 **⇧⌘P**。报告只复制到本机剪贴板 |
| [使用 Chrome 插件](docs/browser-start.md#加载扩展) | 用 `--load-extension` 加载兼容的 MV2 或 MV3 扩展目录、ZIP 或 CRX |

<a name="浏览器桌面应用与命令行工具基准"></a>

## 性能对比

以下为 Windows x64 实测。点击产品名查看完整数据和测试条件。

| 测试项目 | Verve | 对照 |
|---|---|---|
| [浏览器](Performance-Browser.md#简体中文) · GitHub 首页首访 / 复访 | 0.2.4 · **4,541 / 1,843 毫秒** | 0.2.3 · 4,569 / 1,867 毫秒 |
| [Electron](Performance-Electron.md#简体中文) · 运行时体积 | 39.2.0-verve.5 · **50.89 MiB** | Electron 39.8.10 · 325.63 MiB |
| [命令行](Performance-CLI.md#简体中文) · 冷启动 | 0.2.1 · **32.70 毫秒** | Node.js 22.21.1 · 101.11 毫秒 |
| [命令行](Performance-CLI.md#简体中文) · 14 项 JS 测试 | 0.2.1 在 **8 项**中更快 | Node.js 22.21.1 在 **6 项**中更快 |

浏览器数据为两版基准构建各跑三轮 `--check` 的加载耗时中位数，差异小于轮次间波动。

## 从源码构建

| 项目 | 文档入口 |
|---|---|
| 浏览器 | [构建与运行](docs/building.md#browser) · [渲染架构](docs/building.md#architecture) |
| JavaScript 和 TypeScript | [命令行指南](https://github.com/Quorafind/verve/blob/main/docs/verve-cli.md) · [示例](docs/building.md#showcase) |
| [@verve/electron](https://github.com/Quorafind/verve/tree/main/crates/verve-electron-npm/electron) | [试用现有应用](https://github.com/Quorafind/verve/blob/main/docs/electron/replace-installed-app.md) · [API 兼容性](https://github.com/Quorafind/verve/blob/main/docs/electron/compat.md) |
| Rust | [嵌入 Verve](docs/building.md#embedding) · [WebView](https://github.com/Quorafind/verve/tree/main/crates/verve-webview) |

[参与贡献](https://github.com/Quorafind/verve/blob/main/CONTRIBUTING.md) · [安全反馈](https://github.com/Quorafind/verve/blob/main/SECURITY.md) · [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)

## 友情链接

[LINUX DO](https://linux.do/)
