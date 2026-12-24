# Verve Documentation

Welcome to the Verve documentation index. Documents are organized into **user guides**, **engine & performance references**, and **internal engineering design records**.

---

## User Guides

- **[Verve CLI (Node.js & TypeScript Replacement)](verve-cli.md)** — Running `.js`/`.mjs`/`.cjs`/`.ts`/`.mts`/`.cts`, `verve install`, zero-trust permissions, code cache, proxy settings, and supported Node 22 + Web APIs.
- **[Showcase & Self-Test Packs](../examples/showcase/README.md)** ([中文指南](../examples/showcase/README.zh-CN.md)) — Ready-to-run Electron `.asar` packs and Node.js CLI verification scenarios.
- **[Replacing an Installed Electron App](electron/replace-installed-app.md)** — Safe step-by-step instructions to run an installed Electron app (such as Obsidian) on Verve's single-binary `electron.exe`.
- **[Electron Compatibility Matrix & Known Gaps](electron/compat.md)** — Real-app verification notes and tracked compatibility gaps.
- **[@verve/electron npm Package Guide](../crates/verve-electron-npm/electron/README.md)** — Using the npm alias (`electron@npm:@verve/electron`), `electron-builder`, `@electron/packager`, `electron-forge`, and `ELECTRON_MIRROR`.

---

## Engine, Performance & Architecture

- **[Cranelift JIT Design & Coverage](jit.md)** — How Boa's baseline JIT works in Verve, runtime toggles (`VERVE_JIT=0`, `--jitless`), macOS `MAP_JIT` signing, and safety model.
- **[Startup & Code Cache Architecture](startup.md)** — Bytecode cache signing, warm/cold startup behavior.
- **[Electron Performance & Profiling Guide](electron/perf.md)** — Measuring startup, memory, IPC, 2,000-row scrolling, `VERVE_TRACE_STARTUP`, and `VERVE_JS_PROFILE` flame graphs.
- **[JS Throughput & Scaling Benchmarks](electron/perf-js.md)** — Reproducible JS benchmark suite (`scripts/js-bench/`) and optimization history.
- **[CSS 兼容进度](css-compat-progress.md)** — CSS 兼容批次、回归测试、性能复测结果与下一步候选。
- **[Binary Size Budget](electron/size.md)** — Cargo release profile choices, feature flags, and size breakdown.
- **[Boa Subtree Patches](../boa/SU.md)** — Complete record of Verve's patches on top of Boa 0.22.0.

---

## Engineering Archive (Internal Implementation Packages)

The documents below record the original milestone plan and per-package implementation contracts (`P00`–`P84`) kept for historical reference and contributor context:

- **[Electron Architecture & Package Overview](electron/README.md)**
- **[Coding Style & Lint Rules](electron/style.md)** — Checked automatically by `scripts/style-check.sh`.
- **[Development Conventions](electron/conventions.md)**
- **[Implementation Packages (`docs/electron/packages/`)](electron/packages/)** — 63 package specs covering M0–M4 and the P60–P84 JS/layout/startup performance lines.
