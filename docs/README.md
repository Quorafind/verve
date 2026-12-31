# Verve Documentation

Verve is a GPU-accelerated web browser built from scratch in Rust. [Download the browser](https://github.com/Quorafind/verve/releases?q=browser-v), [build it from source](building.md#browser) or [try the engine online](https://verve.rs/#sandbox).

The browser shares its JavaScript engine with the Verve CLI and embedded runtime. Desktop apps and embedded [web views](../crates/verve-webview/) also reuse the page layout and rendering code.

---

## User Guides

### Browser

- **[Install and use Verve](browser-start.md)** ([中文](browser-start.md#简体中文)) · [Feedback reports](browser-feedback.md) · [Build and embed](building.md)
- **[Verve 浏览器与 Electron 窗口布局](browser-components.zh-CN.md)** — 在主窗口拖放面板，或按需将原生控件挂到 Electron 窗口。
- **[Workspaces](browser-workspaces.md)** ([中文指南](browser-workspaces.zh-CN.md)) — Navigate tabs, manage spaces and open split views.
- **[Automation](browser-automation.md)** — Control the browser and inspect pages from scripts.
- **[Website protection](browser-protection.md)** (中文) — Manage ad blocking, tracking protection and local rules.
- **[GPUI and Rune](browser-gui.zh-CN.md)** (中文) — Build and test the native browser windows.

### Runtime and desktop apps

- **[Verve CLI (Node.js & TypeScript Replacement)](verve-cli.md)** — Running `.js`/`.mjs`/`.cjs`/`.ts`/`.mts`/`.cts`, `verve install`, zero-trust permissions, code cache, proxy settings, and supported Node 22 + Web APIs.
- **[Showcase & Self-Test Packs](../examples/showcase/README.md)** ([中文指南](../examples/showcase/README.zh-CN.md)) — Ready-to-run Electron `.asar` packs and Node.js CLI verification scenarios.
- **[Replacing an Installed Electron App](electron/replace-installed-app.md)** — Safe step-by-step instructions to run an installed Electron app (such as Obsidian) on Verve's single-binary `electron.exe`.
- **[Electron Compatibility Matrix & Known Gaps](electron/compat.md)** — Real-app verification notes and tracked compatibility gaps.
- **[@verve/electron npm Package Guide](../crates/verve-electron-npm/electron/README.md)** — Using the npm alias (`electron@npm:@verve/electron`), `electron-builder`, `@electron/packager`, `electron-forge`, and `ELECTRON_MIRROR`.

---

## Engine, Performance & Architecture

- **Benchmark results** — [Browser](../Performance-Browser.md) · [Electron](../Performance-Electron.md) · [CLI](../Performance-CLI.md)
- **[Browser performance](browser-performance.md)** ([中文指南](browser-performance.zh-CN.md)) — Measure page loading and rendering in Verve Browser.

- **[Cranelift JIT Design & Coverage](jit.md)** — How Boa's baseline JIT works in Verve, runtime toggles (`VERVE_JIT=0`, `--jitless`), macOS `MAP_JIT` signing, and safety model.
- **[Startup & Code Cache Architecture](startup.md)** — Bytecode cache signing, warm/cold startup behavior.
- **[Electron Performance & Profiling Guide](electron/perf.md)** — Measuring startup, memory, IPC, 2,000-row scrolling, `VERVE_TRACE_STARTUP`, and `VERVE_JS_PROFILE` flame graphs.
- **[JS Throughput & Scaling Benchmarks](electron/perf-js.md)** — Reproducible JS benchmark suite (`scripts/js-bench/`) and optimization history.
- **[CSS 兼容进度](css-compat-progress.md)** — CSS 兼容批次、回归测试、性能复测结果与下一步候选。
- **[Binary Size Budget](electron/size.md)** — Cargo release profile choices, feature flags, and size breakdown.
- **[Boa Subtree Patches](../crates/boa/SU.md)** — Complete record of Verve's patches on top of Boa 0.22.0.
- **[Taffy layout algorithms](../crates/taffy/README.md)** — Local block, flexbox, grid and float layout code and tests.

---

## Engineering Archive (Internal Implementation Packages)

Earlier notes refer to `boa/` and `patches/taffy/`. The current paths are [`crates/boa/`](../crates/boa/) and [`crates/taffy/`](../crates/taffy/).

The documents below record the original milestone plan and per-package implementation contracts (`P00`–`P84`).

- **[Electron Architecture & Package Overview](electron/README.md)**
- **[Coding Style & Lint Rules](electron/style.md)** — Checked automatically by `scripts/style-check.sh`.
- **[Development Conventions](electron/conventions.md)**
- **[Implementation Packages (`docs/electron/packages/`)](electron/packages/)** — 63 package specs covering M0–M4 and the P60–P84 JS/layout/startup performance lines.
