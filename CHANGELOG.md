# Changelog

All notable changes to **Verve** (`verve` CLI, Verve `electron` runtime, and `verve-browser`) are documented in this file.

---

## [v0.2.0 / electron v39.2.0-verve.2 / browser v0.1.0] — 2026-12-07

Major engine, web-standards, and multi-product release introducing **JIT v2**, **Node-API (N-API v10)**, and the inaugural **Verve Browser** release.

### Core Engine — JIT v2 & Immix GC (`verve`, `electron`, `verve-browser`)
- **3-tier execution pipeline**: T0 bytecode interpreter + `boa_masm` T1 single-pass template baseline JIT + `boa_mir` / Cranelift T2 SSA optimizing compiler with CacheIR inline caches, OSR, speculative inlining, scalar replacement of aggregates (SRA), and lazy deoptimization (`x86_64` native codegen; automatic T0 interpreter fallback on `aarch64` and non-executable hosts).
- **Self-built moving generational GC (`boa_heap`)**: Immix block allocator with TLAB fast allocation, nursery `StringCell` / owned ropes, immortal `PermSpace` string literals, and `boa_regex` R2 JIT with SWAR prefilters.
- **Performance & correctness**: All 14/14 P60 JS throughput benchmarks now run within **0.3×–2.5× of Node.js v22 (V8)** (5/14 beating V8 outright), and all 5 Classic benchmarks within **2.4×–6.7× of V8**, with **0 differences / 0 panics** across 47,536 official `test262` (`language` + `built-ins`) differential tests (`t0` vs `t2-eager`).

### `verve-browser` v0.1.0 — Inaugural Release
- **Standalone multi-tab pure-Rust web browser** built directly on `verve` (with JIT v2 enabled and clamped per-tab executable memory budgets), `verve-dom`, `verve-layout`, `verve-page`, `verve-webview`, `verve-gpu`, and GPUI — zero Chromium, zero Electron dependencies.
- **Zero-trust tab sandboxing**: Per-tab isolate threads with zero Node globals, zero filesystem access, clamped per-tab JIT limits (16 MiB live / 64 MiB total / 4,000 functions), `--jitless` switch, background tab throttling, hibernation, and tab discard.
- **Modern web capabilities**: Cross-platform `wgpu`-backed **WebGL 1/2 & WebGPU** (`<canvas>` / `OffscreenCanvas`), HTML5 `<video>`/`<audio>` + **MSE (fMP4 + Windows Media Foundation)** with built-in controls, system proxy detection, and headless verification/screenshot CLI (`verve-browser --check <url> [--screenshot out.png]`).

### Web Standards, DOM & Networking (`verve`, `verve-dom`, `verve-electron`, `verve-browser`)
- **Multi-frame & cross-origin security**: Per-frame realms and `WindowProxy` origin guards, `X-Frame-Options` / CSP `frame-ancestors`, same-origin policy, CORS preflight & caching, credentials-aware cookies, and `webFrameMain` frame enumeration in Electron.
- **Fetch, XHR, XML & Workers**: Spec-compliant `XMLHttpRequest` (sync/async, `responseXML`), XML document parsing/serialization, `FormData` HTML serialization, `FileReader`, Worker `importScripts`/`XMLHttpRequest`, Fetch security hardening, Headers WebIDL, and `AbortSignal` following.
- **Global `Origin` & Web Messaging**: WHATWG `Origin` API, `<iframe sandbox>` `DOMTokenList`, `SVGAElement` origin/href, Blob creator-origin inheritance, spec-compliant trusted `MessageEvent`, strict `[Symbol.iterator]` transfer validation, atomic `MessagePort` structured-clone transfer with unified FIFO queue, and shared `BroadcastHub` routing `BroadcastChannel` across same-origin iframes and Workers.

### `verve` CLI v0.2.0 & `electron` v39.2.0-verve.2
- **Node-API (N-API v10) native addons**: Support for loading `.node` native addons via `require()` and `process.dlopen()` (`--allow-addons`), with host symbol export across Windows, Linux, and macOS.
- **Six-platform release automation**: Added `browser-release.yml` alongside `verve-release.yml` and `electron-release.yml`.

---

## [v0.1.0 / electron v39.2.0-verve.1] — 2026-12-02

Initial public release of both Verve products from one pure-Rust workspace.

### `verve` CLI (Node.js & TypeScript Alternative)
- **Native Node 22 + Web APIs in pure Rust** (zero JS polyfills): CommonJS & ESM interop (`exports`/`imports`, `require(esm)`), `fs`, `path`, `os`, `crypto`, `zlib` (gzip/deflate/brotli), `stream`, `buffer`, `http`/`https`, `tls` (rustls), `net`, `dgram`, `dns`, `child_process`, `worker_threads`, `vm`, `util`, `assert`, `async_hooks`, `readline`, `fetch`, `WebSocket`, Web Streams, WebCrypto, `WebAssembly` (wasmi), `Intl`, and `indexedDB`.
- **Full symmetric & asymmetric cryptography** (`node:crypto` + `crypto.subtle`): SHA/MD5, HMAC, PBKDF2, HKDF, scrypt, AES (GCM/CBC/CTR/ECB/KW), RSA (generate, PKCS#1 v1.5, RSA-PSS, RSA-OAEP, PKCS#1 encrypt/decrypt), ECDSA & ECDH (P-256 / P-384), Ed25519, X25519, PEM/DER/JWK/X.509 public-key extraction, and `KeyObject.from(CryptoKey)`.
- **Zero-config native TypeScript execution**: `verve run` / `import` / `require` now run `.ts`, `.mts`, and `.cts` directly via `oxc` (in-place type stripping with automatic transform fallback for `enum` and parameter properties).
- **Built-in package installer (`verve install`)**: Resolves and installs `package.json` dependencies into `node_modules` with lockfile v3 support and SHA-512 integrity verification — without Node or npm and without running lifecycle scripts.
- **Zero-trust permission sandbox**: Default deny (`ERR_ACCESS_DENIED`) supporting both Deno flags (`--allow-read`, `--allow-write`, `--allow-net`, `--allow-run`, `-A`) and Node flags (`--permission`, `--allow-fs-read`, `--allow-fs-write`).
- **Cranelift JIT & persistent bytecode code cache**: Enabled by default (`--jitless` and `--no-code-cache` supported), plus built-in 1,000 Hz JS sampling profiler (`VERVE_JS_PROFILE`).

### `electron` (`@verve/electron`, API 39.2.0) — Zero-Chromium Electron Replacement
- **Single-binary ~38.4 MiB runtime** (Windows x64 stripped release with Cranelift JIT) — **8.5× smaller** than Electron 39.8.10 (325.6 MiB, 74 files).
- **Pure-Rust rendering stack**: `verve-dom` (DOM + CSS cascade + Canvas 2D) → `verve-layout` (Taffy + inline/CJK shaping + incremental relayout + SVG + CSS masks) → GPUI GPU window shell.
- **Electron 39 API coverage**: `app`, `BrowserWindow`, `webContents`, `ipcMain`/`ipcRenderer`, `contextBridge`, `preload`, `protocol`, `session`, `net`, `dialog`, `Menu`, `Tray`, `clipboard`, `shell`, `screen`, `nativeTheme`, `nativeImage`, `safeStorage`, `globalShortcut`, `Notification`, `utilityProcess`, Electron fuses, and `.asar` header + block integrity validation.
- **Three drop-in adoption paths**: direct `.asar` launch / drag-and-drop, `@verve/electron` npm alias (`electron-builder`, `@electron/packager`, `electron-forge` compatible), and `ELECTRON_MIRROR` / in-place executable swap.
- **Real-world benchmarks (Windows 10 x64 vs Electron 39.8.10)**:
  - Obsidian 1.9.14: **561 ms** startup median vs 668 ms (**−16.0%**), **249.6 MiB** idle RAM vs 436.9 MiB (**−43%**), **65.2 MiB** total app size vs 353.1 MiB (**5.4× smaller**).
  - Multi-`.asar` startup: `quick-start.asar` 365 ms vs 504 ms (−27.6%), `react-vite.asar` 367 ms vs 532 ms (−31.0%), `cjk-js-stress.asar` 378 ms vs 542 ms (−30.3%), `list2000.asar` 502 ms vs 558 ms (−10.0%).
  - Single-window IPC `invoke` p50 **0.070 ms**; 2,000-row list scroll **60 fps** (0 dropped frames).

### Showcase Packs & Release Automation
- Added zero-dependency self-test packs in [`examples/showcase/`](examples/showcase/README.md) covering 5 Electron scenarios (4 standalone `.asar` apps + safe installed-app copy helper) and 5 Node.js CLI scenarios (including a `verve` vs `node` comparison runner).
- Added unified 6-platform GitHub Actions release workflows for both `verve` CLI and `electron` (`@verve/electron`), with automatic Draft GitHub Release assembly on tag push.
