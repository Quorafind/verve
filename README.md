# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/verve-icons/verve-bw-mark-white.svg"><img src="assets/verve-icons/verve-bw-mark-black.svg" width="38" height="38" align="middle" alt=""></picture> Verve

**A GPU-accelerated browser built in Rust.** Verve runs JavaScript, lays out pages and draws them on the GPU without Chromium or V8.

[**Download**](https://github.com/Quorafind/verve/releases?q=browser-v) · [Try online](https://verve.rs/#sandbox) · [Documentation](https://github.com/Quorafind/verve/tree/main/docs) · [Roadmap](ROADMAP.md) · [Changelog](https://github.com/Quorafind/verve/blob/main/CHANGELOG.md) · [简体中文](README.zh-CN.md)

## Quick start

Browser **0.2.4** uses Rune by default. Extract the archive for Windows, macOS or Linux and open Verve Browser. Windows also has online and offline installers. [Setup guide](docs/browser-start.md#english)

| In the browser | How to use it |
|---|---|
| Inspect a page | **F12 → Elements** for the DOM and styles, **Network** for requests |
| Diagnose a slow tab | **F12 → Performance** to see loading, input and frame timings |
| [Copy a report](docs/browser-start.md#reports) | Before reloading, press **Ctrl+Shift+P** (**⇧⌘P** on Mac). Nothing is uploaded. |
| [Chrome extensions](docs/browser-start.md#extensions) | Use `--load-extension` with a compatible MV2 or MV3 folder, ZIP or CRX |

<a name="browser-desktop-app-and-cli-benchmarks"></a>

## Performance

Windows x64. Select a product for measurements and test conditions.

| Workload | Verve | Comparison |
|---|---|---|
| [Browser](Performance-Browser.md#english) · GitHub load, first / repeat | 0.2.4 · **4,541 / 1,843 ms** | 0.2.3 · 4,569 / 1,867 ms |
| [Electron](Performance-Electron.md#english) · runtime size | 39.2.0-verve.5 · **50.89 MiB** | Electron 39.8.10 · 325.63 MiB |
| [CLI](Performance-CLI.md#english) · cold start | 0.2.1 · **32.70 ms** | Node.js 22.21.1 · 101.11 ms |
| [CLI](Performance-CLI.md#english) · 14 JS workloads | 0.2.1 led in **8** | Node.js 22.21.1 led in **6** |

Browser times are medians of three `--check` runs per benchmark build. Differences were within run-to-run variation.

## Building from source

| Project | Start here |
|---|---|
| Browser | [Build and run](docs/building.md#browser) · [Rendering architecture](docs/building.md#architecture) |
| JavaScript and TypeScript | [CLI guide](https://github.com/Quorafind/verve/blob/main/docs/verve-cli.md) · [Examples](docs/building.md#showcase) |
| [@verve/electron](https://github.com/Quorafind/verve/tree/main/crates/verve-electron-npm/electron) | [Run an app](https://github.com/Quorafind/verve/blob/main/docs/electron/replace-installed-app.md) · [API compatibility](https://github.com/Quorafind/verve/blob/main/docs/electron/compat.md) |
| Rust | [Embed Verve](docs/building.md#embedding) · [WebView](https://github.com/Quorafind/verve/tree/main/crates/verve-webview) |

[Contribute](https://github.com/Quorafind/verve/blob/main/CONTRIBUTING.md) · [Security](https://github.com/Quorafind/verve/blob/main/SECURITY.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)

## Friends

[LINUX DO](https://linux.do/)
