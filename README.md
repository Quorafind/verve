# Verve

**Verve is a GPU-accelerated web browser built from scratch in Rust.**

Verve loads pages, runs JavaScript, lays out text and images, and draws the result in a native window without Chromium or V8. Its Rust engine also powers a JavaScript and TypeScript CLI, embedded web views, and desktop apps.

[Website](https://verve.rs/) · [Live engine playground](https://verve.rs/#sandbox) · [Download browser v0.1.5](https://github.com/Quorafind/verve/releases/tag/browser-v0.1.5)

[中文文档](README.zh-CN.md) · [CLI Guide](docs/verve-cli.md) · [Showcase & Self-Test Packs](examples/showcase/README.md) · [Documentation Index](docs/README.md) · [Changelog](CHANGELOG.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Browser CI Rust 1.98](https://img.shields.io/badge/browser%20CI-Rust%201.98-orange.svg)](.github/workflows/browser-release.yml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

## Try Verve Browser

Browser v0.1.5 ships with the GPUI desktop interface. Download the x64 or arm64 archive for Windows, macOS, or Linux, extract it, and run `verve-browser.exe` or `./verve-browser`. You can also edit HTML, CSS, and JavaScript in the online playground.

With `verve-browser` on your PATH, open a site or capture the built-in start page offline.

```sh
verve-browser https://verve.rs
verve-browser --check verve://start --screenshot start.png
```

Each tab runs JavaScript in its own isolate. `verve-net` fetches resources, `verve-dom` builds the DOM and computes styles, `verve-layout` lays out the page, and `verve-webview` paints it in a GPUI window. The browser supports HTML5 media, MSE, WebGL 1/2, and WebGPU. It can put background tabs to sleep or discard them to free memory.

**Web compatibility is evolving.** Layout, scripts, and video playback may differ across browsers. Version 0.1.5 lacks WebRTC, Widevine DRM, and Chrome extensions.

**In development.** The experimental Rune interface and the GPU compositing and direct video presentation code shared by Rune and GPUI are on the development branch. They are not included in v0.1.5.

## Tools and apps built on the engine

### JavaScript and TypeScript CLI (`verve`)

The `verve` CLI uses the browser’s JavaScript engine to run scripts, services, and tools from a single executable.

- **Native Node 22 + Web APIs**: CommonJS & ESM interop (`exports`/`imports`, `require(esm)`), Node-API (N-API v10) `.node` native addons, `fs`, `path`, `os`, `crypto` (hashes, HMAC, PBKDF2/HKDF/scrypt, AES, RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519), `zlib` (gzip/deflate/brotli), `stream`, `buffer`, `http`/`https`, `tls` (rustls), `net`, `dgram`, `dns`, `child_process`, `worker_threads`, `vm`, `util`, `assert`, `async_hooks`, `readline`, plus `fetch`, `WebSocket`, Web Streams, WebCrypto, `URL`/`URLPattern`, `Origin`, `MessageChannel`/`BroadcastChannel`, `Blob`/`File`, `Intl`, `WebAssembly` (wasmi), and `indexedDB`.
- **Zero-config TypeScript**: Run `.ts`, `.mts`, and `.cts` directly (in-place type stripping via `oxc` with automatic transform fallback for `enum` / parameter properties).
- **Built-in package installer (`verve install`)**: Install `package.json` dependencies into `node_modules` with `package-lock.json` v3 support and SHA-512 integrity checks — **without Node or npm**, never executing untrusted lifecycle scripts.
- **Zero-trust permission sandbox**: Permissions are enforced by default (`ERR_ACCESS_DENIED`), accepting both Deno flags (`--allow-read`, `--allow-write`, `--allow-net`, `--allow-run`, `-A`) and Node flags (`--permission`, `--allow-fs-read`, `--allow-fs-write`).
- **Fast repeats**: Persistent user-signed bytecode cache is enabled automatically.

### Desktop runtime (`electron`, `@verve/electron`)

Desktop apps reuse the browser’s DOM, layout, and rendering code. The runtime supports a subset of the Electron 39.2.0 APIs, including `app`, `BrowserWindow`, `webContents`, `webFrameMain`, `ipcMain`/`ipcRenderer`, `contextBridge`, `preload`, `protocol`, `session`, `net`, `dialog`, `Menu`, `Tray`, `clipboard`, `shell`, `screen`, `nativeTheme`, `nativeImage`, `safeStorage`, `globalShortcut`, `Notification`, `utilityProcess`, Electron fuses, and `.asar` integrity validation.

## Desktop and CLI benchmarks

These measurements cover desktop apps and the CLI. They do not measure browser page loads or rendering.

Measured on Windows 10 x64 (Ryzen 9 7950X, Rust 1.95, stripped release build with Cranelift JIT) against **Electron 39.8.10**:

### Footprint & Obsidian 1.9.14 Real-App Comparison (v0.1.0 Baseline)

| Metric | Verve Electron | Electron 39.8.10 | Difference |
|---|---:|---:|---|
| Runtime binary footprint | **38.37 MiB** (v0.1.0) / **44.79 MiB** (v2 + JIT v2 & N-API) | 325.63 MiB (74 files) | **7.3×–8.5× smaller** |
| Obsidian 1.9.14 total app footprint | **65.80 MiB** | 353.06 MiB | **5.4× smaller (−81.4%)** |
| Obsidian 1.9.14 startup to note ready (median of 5) | **561 ms** (best 545 ms) | 668 ms | **16.0% faster** |
| Obsidian 1.9.14 idle memory | **249.6 MiB** | 436.9 MiB | **43% less RAM** |
| Single-window `ipcRenderer.invoke` p50 | **0.070 ms** | ~0.1 ms | **In-process thread IPC** |
| 2,000-row list scroll | **60 fps (0 dropped)** | 60 fps (0 dropped) | **Matches 60 Hz refresh** |

### Multi-`.asar` Startup Comparison (Launch to Ready)

| `.asar` App | Verve Electron | Electron 39.8.10 | Speedup |
|---|---:|---:|---|
| Minimal launcher (`src.asar`) | **95 ms** | 446 ms | **4.7× faster** |
| Quick Start (`quick-start.asar`) | **365 ms** | 504 ms | **−27.6%** |
| React + Vite SPA (`react-vite.asar`) | **367 ms** | 532 ms | **−31.0%** |
| CJK + Emoji + SVG + Async I/O stress (`cjk-js-stress.asar`) | **378 ms** | 542 ms | **−30.3%** |
| 2,000-row large DOM (`list2000.asar`) | **502 ms** | 558 ms | **−10.0%** |

### Verve CLI (`v0.2.1`, JIT v2) vs Node.js `v22.21.1` (V8)

Measured on Windows 10 x64 (Ryzen 9 7950X, Rust 1.95, median of 5 runs; full methodology and logs in [docs/electron/perf-js.md](docs/electron/perf-js.md)):

#### P60 JS Throughput Suite (**8/14 faster than Node.js v22.21.1**)

| Benchmark | Node.js v22 (V8) | Verve v0.2.1 (JIT v2) | Verve / Node |
|---|---:|---:|---:|
| `oo` (1M method calls) | 2.1 ms | **1.0 ms** | **0.48× (2.1× faster)** |
| `sort` (1M numbers) | 166.0 ms | **86.9 ms** | **0.52× (1.9× faster)** |
| `regex` (5k lines) | 1.3 ms | **0.8 ms** | **0.62× (1.6× faster)** |
| `closure` (1M map/filter/reduce) | 18.5 ms | **15.7 ms** | **0.85× (1.2× faster)** |
| `json` (5.4 MB parse/stringify) | 124.6 ms | **107.2 ms** | **0.86× (1.2× faster)** |
| `tokenize` (200 KB sticky regex) | 2.9 ms | **2.5 ms** | **0.86× (1.2× faster)** |
| `fib` (`fib(30)`) | 5.2 ms | **4.5 ms** | **0.87× (1.2× faster)** |
| `mapset` (20k Map/Set churn) | 3.2 ms | **3.1 ms** | **0.97× (faster)** |
| `splitjoin` (20k parts) | 2.2 ms | 2.4 ms | 1.09× |
| `vdom` (2k-node diff × 5) | 2.8 ms | 3.2 ms | 1.14× |
| `typed` (1M × 5 TypedArray) | 4.3 ms | 5.3 ms | 1.23× |
| `alloc` (300k objects) | 8.9 ms | 12.6 ms | 1.42× |
| `concat` (20k appends) | 0.4 ms | 0.6 ms | 1.50× |
| `template` (1k-row table) | 0.1 ms | 0.3 ms | 3.00× |

#### Showcase, Classic Benchmarks & Runtime Comparison

| Benchmark / Dimension | Node.js v22.21.1 (V8) | Verve v0.2.1 (JIT v2) | Comparison |
|---|---:|---:|---|
| Cold start (`-e 1+1`, showcase bench) | 101.11 ms | **32.70 ms** | **3.1× faster cold start** |
| Showcase Crypto+Gzip (native, 256 KiB) | 1.93 ms | **0.71 ms** | **2.7× faster** |
| Showcase RSS | 53.3 MiB | **29.6 MiB** | **44.5% less RAM** |
| Classic `splay` / `navierstokes` / `raytrace` | 11.8 / 3.9 / 5.1 ms | **8.7** / 4.5 / 19.6 ms | **`splay` 1.36× faster**; 1.15× / 3.84× |
| Classic `richards` / `deltablue` | 10.1 / 5.7 ms | 42.5 / 50.0 ms | 4.21× / 8.77× of V8 |
| Distribution footprint (win32-x64) | ~80+ MiB (Node + npm) | **32.81 MiB** (single binary) | **Single file, zero C++ runtime** |
| Native TypeScript (`.ts/.mts/.cts`) | Experimental / flag | **Zero-config built-in (`oxc`)** | Strip + auto transform fallback |
| Package installer & permissions | External `npm`, permissive default | **Built-in `verve install`, zero-trust default** | Never runs lifecycle scripts |
| `test262` JIT differential (`t0` vs `t2-eager`) | — | **47,536 / 47,536 (0 diffs, 0 panics)** | Verified across `language` & `built-ins` |

> Note: Native JIT v2 codegen currently targets `x86_64` and falls back cleanly to the T0 interpreter on `aarch64`.

---

## Quick Start

### Using `verve` (JavaScript / TypeScript CLI)

Download the release archive for your platform from [GitHub Releases](https://github.com/Quorafind/verve/releases) or build from source:

```sh
# Run JavaScript or TypeScript directly (zero config)
verve run --allow-read=. app.ts
verve run --allow-net server.mjs
verve run -e "console.log(process.versions)"

# Grant everything (Deno-compatible shortcut)
verve run -A script.js

# Install package.json dependencies without Node or npm
verve install
```

See the full flag and API reference in [docs/verve-cli.md](docs/verve-cli.md).

### Using Verve `electron` (3 integration options)

1. **Direct `.asar` execution (fastest way to try)**:
   ```sh
   ./electron path/to/app.asar
   # Or double-click electron.exe and drag-and-drop any .asar file onto its window.
   ```
2. **npm alias in any Electron project**:
   ```sh
   npm i -D electron@npm:@verve/electron
   npx electron .
   ```
   Supports `electron-builder` (`electronDist: "node_modules/electron/dist"`, `electronVersion: "39.2.0"`), `@electron/packager`, `electron-forge`, and `@electron/fuses`.
3. **Download mirror (`@electron/get`)** or **in-place exe swap**:
   ```sh
   ELECTRON_MIRROR=https://github.com/Quorafind/verve/releases/download/
   ELECTRON_CUSTOM_DIR=electron-v{{ version }}
   ```
   See [docs/electron/replace-installed-app.md](docs/electron/replace-installed-app.md) for replacing an installed app's executable safely.

---

## Try the Showcase & Self-Test Packs

Ready-to-run test packs covering both products live in [`examples/showcase/`](examples/showcase/README.md) (and are attached to every GitHub Release as `verve-showcase-pack.zip`):

- **Electron `.asar` packs**: Quick Start + live IPC benchmark, SPA Dashboard with CSS variable theming, 2,000-row scroll HUD, CJK/Emoji Markdown editor with async file I/O, and a zero-risk script to test Verve on a copy of an installed Electron app.
- **Node.js CLI scenarios**: Native `http` + `fetch` REST server, zero-config `.ts`/`.mts`/`.cts` interop, `stream` + `zlib` + `crypto` pipeline, zero-trust sandbox demo, and a side-by-side `verve` vs `node` benchmark runner.

```sh
# Build the .asar showcase packs locally
node examples/showcase/build-packs.mjs --out dist-showcase

# Run all Node.js scenarios
verve run -A examples/showcase/node/run-all.mjs target/release/verve

# Run all Electron .asar scenarios automatically
node examples/showcase/electron/run-all.mjs target/release/electron dist-showcase/electron-asar
```

---

## Embedding Verve in Rust

Verve can also be embedded directly into any Rust application via `verve::Runtime` and `verve::isolate` (each isolate runs on its own thread with panic containment and `Isolate::interrupt`):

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

---

## Building From Source

Browser releases use **Rust 1.98** (and on Linux, GPUI system packages: `libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev pkg-config`):

```sh
# Build the standalone Node.js/TypeScript CLI (with JIT v2)
cargo build --locked --release --bin verve --features jit

# Build the Electron 39 binary (with JIT v2)
cargo build --locked --release -p verve-gpui --bin electron --features jit

# Build the standalone multi-tab web browser (with JIT v2)
cargo build --locked --release -p verve-browser --bin verve-browser --features jit

# Run tests
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

### Repository Structure

```text
src/                       Verve core runtime & `verve` CLI (Node 22 + Web APIs, oxc TS, npm installer)
boa/                       Verve standalone JS engine workspace (JIT v2 T0/T1/T2, boa_heap Immix GC, boa_regex R2 JIT)
crates/
  verve-dom/               Headless DOM, CSS cascade, Canvas 2D (tiny-skia), optional WebGL/WebGPU
  verve-gpu/               Cross-platform wgpu-backed WebGPU & WebGL 1/2 engine
  verve-layout/            Block/Flex/Grid/Float layout (taffy), inline & CJK shaping, DisplayList
  verve-page/              Shared Electron-free page engine glue (layout bridge, images, HTML5 media/MSE)
  verve-webview/           Embeddable GPUI webview component
  verve-browser/           Standalone multi-tab sandboxed web browser (`verve-browser`, `verve-wpt`)
  verve-napi/              Node-API (N-API v10) native `.node` addon host
  verve-asar/              .asar archive reader, integrity validator & VFS overlay
  verve-electron/          Electron 39 API, Hub, main/renderer isolates & headless test shell
  verve-gpui/              GPUI window shell, display list painter, native menu/tray & `electron` binary
  verve-electron-npm/      @verve/electron npm package templates & dist/asar packagers
examples/showcase/         Ready-to-run Electron (.asar) & Node.js CLI self-test scenarios
docs/                      User guides, compatibility matrix, JIT & architecture docs
```

---

## Known Limitations (v0.2.1 / v39.2.0-verve.4 / browser v0.1.5)

- **JIT v2 AArch64 codegen**: T1/T2 native code generation currently targets `x86_64`; `aarch64` builds run safely on the T0 interpreter until AArch64 codegen lands.
- **Chromium-only features**: WebRTC, `printToPDF`, `desktopCapturer`, Chrome extensions, `<webview>`, Widevine/DRM, and Chrome DevTools Protocol remain out of scope (`WebGL 1/2` and `WebGPU` are enabled in `verve-browser` and opt-in via `verve-dom`'s `gpu` feature; use `VERVE_TRACE_STARTUP` and `VERVE_JS_PROFILE` for profiling, see [docs/electron/perf.md](docs/electron/perf.md)).
- **Encrypted private-key PEMs / PKCS#12 (`.pfx`)**: `node:crypto` & WebCrypto cover symmetric (AES/HMAC/PBKDF2/HKDF/scrypt) and asymmetric (RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519, X.509 public-key extraction) algorithms on unencrypted PEM/DER/JWK keys; passphrase-encrypted PEMs and `.pfx` containers are not yet supported.

For the full real-app gap list and compatibility tracking, see [docs/electron/compat.md](docs/electron/compat.md).

---

## Contributing & License

Contributions, bug reports, and real-app compatibility reports are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

Dual-licensed under **[MIT](LICENSE-MIT)** OR **[Apache-2.0](LICENSE-APACHE)**, at your option.
