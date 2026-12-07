# Verve

**A lightweight Rust JavaScript/TypeScript runtime — delivering a standalone Node.js alternative (`verve`), a single-binary zero-Chromium Electron 39 replacement (`electron`), and a standalone multi-tab web browser (`verve-browser`).**

[中文文档](README.zh-CN.md) · [CLI Guide](docs/verve-cli.md) · [Showcase & Self-Test Packs](examples/showcase/README.md) · [Documentation Index](docs/README.md) · [Changelog](CHANGELOG.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust 1.95](https://img.shields.io/badge/rust-1.95-orange.svg)](Cargo.toml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

---

## Why Verve?

Traditional JavaScript desktop and server stacks pull in hundreds of megabytes of C++ runtime and Chromium. Verve rebuilds the stack in **Rust** (zero Chromium, zero V8/libuv/OpenSSL/Skia C++, zero JS polyfills — only OS window/GPU FFI and `ring`'s audited crypto primitives underneath):

- **Zero JS polyfills**: Every Node.js module, Web API, DOM node, CSS cascade rule, layout box, and Electron API is implemented natively in Rust on top of a heavily customized [Boa](https://github.com/boa-dev/boa) fork featuring **JIT v2** (T0 interpreter + `boa_masm` T1 template JIT + `boa_mir`/Cranelift T2 SSA optimizing compiler), an Immix generational moving GC (`boa_heap`), and a persistent bytecode code cache.
- **Zero Chromium**: Desktop apps render via `verve-dom` (DOM + CSS cascade) → `verve-layout` (Taffy + inline/CJK text shaping on the renderer thread) → [GPUI](https://www.gpui.rs/) GPU-accelerated painting.
- **Single-process, multi-threaded isolates**: Electron's main process and each renderer run in isolated Rust threads (`verve::isolate`) with independent heaps, structured-clone IPC, and crash isolation — cutting memory and IPC overhead dramatically.

---

## Three Products, One Codebase

### 1. `verve` — Lightweight Node.js & TypeScript Runtime

A single-binary Rust runtime (~30 ms cold start vs ~67 ms on Node.js) built for running modern JS/TS scripts, services, and tools safely:

- **Native Node 22 + Web APIs**: CommonJS & ESM interop (`exports`/`imports`, `require(esm)`), Node-API (N-API v10) `.node` native addons, `fs`, `path`, `os`, `crypto` (hashes, HMAC, PBKDF2/HKDF/scrypt, AES, RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519), `zlib` (gzip/deflate/brotli), `stream`, `buffer`, `http`/`https`, `tls` (rustls), `net`, `dgram`, `dns`, `child_process`, `worker_threads`, `vm`, `util`, `assert`, `async_hooks`, `readline`, plus `fetch`, `WebSocket`, Web Streams, WebCrypto, `URL`/`URLPattern`, `Origin`, `MessageChannel`/`BroadcastChannel`, `Blob`/`File`, `Intl`, `WebAssembly` (wasmi), and `indexedDB`.
- **Zero-config TypeScript**: Run `.ts`, `.mts`, and `.cts` directly (in-place type stripping via `oxc` with automatic transform fallback for `enum` / parameter properties).
- **Built-in package installer (`verve install`)**: Install `package.json` dependencies into `node_modules` with `package-lock.json` v3 support and SHA-512 integrity checks — **without Node or npm**, never executing untrusted lifecycle scripts.
- **Zero-trust permission sandbox**: Permissions are enforced by default (`ERR_ACCESS_DENIED`), accepting both Deno flags (`--allow-read`, `--allow-write`, `--allow-net`, `--allow-run`, `-A`) and Node flags (`--permission`, `--allow-fs-read`, `--allow-fs-write`).
- **Fast repeats**: Persistent user-signed bytecode code cache is enabled automatically.

### 2. `electron` (`@verve/electron`) — Drop-in Electron 39 Replacement

A single lightweight executable (including JIT v2 and N-API v10) implementing Electron 39.2.0's APIs (`app`, `BrowserWindow`, `webContents`, `webFrameMain`, `ipcMain`/`ipcRenderer`, `contextBridge`, `preload`, `protocol`, `session`, `net`, `dialog`, `Menu`, `Tray`, `clipboard`, `shell`, `screen`, `nativeTheme`, `nativeImage`, `safeStorage`, `globalShortcut`, `Notification`, `utilityProcess`, Electron fuses, and `.asar` integrity validation).

### 3. `verve-browser` — Standalone Multi-Tab Web Browser

A zero-Electron, zero-Chromium multi-tab web browser built directly on `verve` (JIT v2 with clamped per-tab code budgets & `--jitless`), `verve-dom`, `verve-layout`, `verve-page`, `verve-webview`, `verve-gpu` (WebGL 1/2 & WebGPU), and GPUI — featuring per-tab zero-trust sandboxing, HTML5 media/MSE, background tab hibernation/discard, and headless `--check` / `--screenshot` verification.

---

## Real-World Benchmarks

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

### Verve CLI (`v0.2.0`, JIT v2 O19) vs Node.js `v22.21.1` (V8)

Measured on Windows 10 x64 (Ryzen 9 7950X, Rust 1.95, `--no-code-cache`, median of 5 runs; full methodology and logs in [docs/electron/perf-js.md](docs/electron/perf-js.md)):

#### P60 JS Throughput Suite (14/14 within 0.3×–2.5× of V8; 5/14 faster than Node.js)

| Benchmark | Node.js v22 (V8) | Verve JIT v2 | Verve T0 Interp | JIT / Node |
|---|---:|---:|---:|---:|
| `oo` (1M method calls) | 2.8 ms | **0.8 ms** | 1,106.7 ms | **0.3× (3.5× faster)** |
| `template` (1k-row table) | 0.2 ms | **0.1 ms** | 0.7 ms | **0.5× (2.0× faster)** |
| `concat` (20k appends) | 0.7 ms | **0.4 ms** | 3.9 ms | **0.6× (1.8× faster)** |
| `fib` (`fib(30)`) | 5.4 ms | **4.7 ms** | 576.5 ms | **0.9× (1.1× faster)** |
| `json` (5.4 MB parse/stringify) | 140.7 ms | **126.0 ms** | 211.5 ms | **0.9× (1.1× faster)** |
| `typed` (1M × 5 TypedArray) | 4.2 ms | **4.7 ms** | 3,371.3 ms | **1.1×** |
| `closure` (1M map/filter/reduce) | 18.5 ms | **21.8 ms** | 659.0 ms | **1.2×** |
| `splitjoin` (20k parts) | 2.7 ms | **3.4 ms** | 13.9 ms | **1.3×** |
| `mapset` (20k Map/Set churn) | 4.0 ms | **5.2 ms** | 30.0 ms | **1.3×** |
| `tokenize` (200 KB sticky regex) | 2.5 ms | **3.3 ms** | 108.0 ms | **1.3×** |
| `sort` (1M numbers) | 168.9 ms | **305.4 ms** | 6,070.0 ms | **1.8×** |
| `regex` (5k lines) | 1.7 ms | **3.7 ms** | 4.9 ms | **2.2×** |
| `vdom` (2k-node diff × 5) | 4.0 ms | **8.7 ms** | 55.7 ms | **2.2×** |
| `alloc` (300k objects) | 9.2 ms | **23.0 ms** | 284.0 ms | **2.5×** |

#### Classic Benchmarks & Runtime Comparison

| Benchmark / Dimension | Node.js v22 (V8) | Verve v0.2.0 (JIT v2) | Comparison |
|---|---:|---:|---|
| `splay` / `navierstokes` / `raytrace` | 8.6 / 3.9 / 5.9 ms | **20.6 / 9.7 / 20.6 ms** | **2.4× / 2.5× / 3.5× of V8** |
| `richards` / `deltablue` | 10.6 / 6.1 ms | **46.9 / 41.0 ms** | **4.4× / 6.7× of V8** |
| Cold start (`-e 0`, showcase bench) | ~67 ms | **~30 ms** | **~2.2× faster cold start** |
| Distribution footprint (win32-x64) | ~80+ MiB (Node + npm) | **31.38 MiB** (single binary) | **Single file, zero C++ runtime** |
| Native TypeScript (`.ts/.mts/.cts`) | Experimental / flag | **Zero-config built-in (`oxc`)** | Strip + auto transform fallback |
| Package installer & permissions | External `npm`, permissive default | **Built-in `verve install`, zero-trust default** | Never runs lifecycle scripts |
| `test262` JIT differential (`t0` vs `t2-eager`) | — | **47,536 / 47,536 (0 diffs, 0 panics)** | Verified across `language` & `built-ins` |

> Note: Native JIT v2 codegen currently targets `x86_64` and falls back cleanly to the T0 interpreter on `aarch64`.

---

## Quick Start

### Using `verve` (Node.js / TypeScript Replacement)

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

### Using Verve `electron` (3 Drop-in Paths)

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

Requires **Rust 1.95** (and on Linux, GPUI system packages: `libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev pkg-config`):

```sh
# Build the standalone Node.js/TypeScript CLI (with JIT v2)
cargo build --locked --release --bin verve --features jit

# Build the drop-in Electron 39 binary (with JIT v2)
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
boa/                       Hard-forked Boa 0.22.0 workspace (JIT v2 T0/T1/T2, boa_heap Immix GC, boa_regex R2 JIT)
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

## Known Limitations (v0.2.0 / v39.2.0-verve.2 / browser v0.1.0)

- **JIT v2 AArch64 codegen**: T1/T2 native code generation currently targets `x86_64`; `aarch64` builds run safely on the T0 interpreter until AArch64 codegen lands.
- **Chromium-only features**: WebRTC, `printToPDF`, `desktopCapturer`, Chrome extensions, `<webview>`, Widevine/DRM, and Chrome DevTools Protocol remain out of scope (`WebGL 1/2` and `WebGPU` are enabled in `verve-browser` and opt-in via `verve-dom`'s `gpu` feature; use `VERVE_TRACE_STARTUP` and `VERVE_JS_PROFILE` for profiling, see [docs/electron/perf.md](docs/electron/perf.md)).
- **Encrypted private-key PEMs / PKCS#12 (`.pfx`)**: `node:crypto` & WebCrypto cover symmetric (AES/HMAC/PBKDF2/HKDF/scrypt) and asymmetric (RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519, X.509 public-key extraction) algorithms on unencrypted PEM/DER/JWK keys; passphrase-encrypted PEMs and `.pfx` containers are not yet supported.

For the full real-app gap list and compatibility tracking, see [docs/electron/compat.md](docs/electron/compat.md).

---

## Contributing & License

Contributions, bug reports, and real-app compatibility reports are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

Dual-licensed under **[MIT](LICENSE-MIT)** OR **[Apache-2.0](LICENSE-APACHE)**, at your option.
