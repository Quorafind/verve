# Changelog

All notable changes to **Verve** (`verve` CLI and Verve `electron` runtime) are documented in this file.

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
