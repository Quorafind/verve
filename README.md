# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/verve-icons/verve-bw-mark-white.svg"><img src="assets/verve-icons/verve-bw-mark-black.svg" width="38" height="38" align="middle" alt=""></picture> Verve

**Verve is a GPU-accelerated web browser built from scratch in Rust.**

Verve loads pages, runs JavaScript, lays out text and images, and composites the result in a native window without Chromium or V8. Its Rust engine also powers a JavaScript and TypeScript runtime, [embedded web views](crates/verve-webview/), desktop apps and the [online playground](https://verve.rs/#sandbox).

[Download the browser](https://github.com/Quorafind/verve/releases?q=browser-v) · [Build from source](#building-from-source) · [Documentation](docs/README.md) · [Changelog](CHANGELOG.md) · [中文文档](README.zh-CN.md)

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Browser CI Rust 1.99.1](https://img.shields.io/badge/browser%20CI-Rust%201.99.1-orange.svg)](.github/workflows/browser-release.yml)
[![Electron API 39.2.0](https://img.shields.io/badge/Electron%20API-39.2.0-47848f.svg)](docs/electron/README.md)
[![Node API 22](https://img.shields.io/badge/Node%20API-22.x-339933.svg)](docs/verve-cli.md)

## Quick start

Download the `verve-browser-v…` archive for your operating system and architecture (x64 or arm64) from [browser releases](https://github.com/Quorafind/verve/releases?q=browser-v). Extract it, then open `verve-browser.exe` on Windows, open `Verve Browser.app` on macOS, or run `./verve-browser` on Linux. For macOS versions up to 0.2.2, run `./verve-browser` from the extracted archive.

**Browser 0.2.4 opens the Rune interface by default.** The standard archives and both Windows installers (online and offline) include it. Press **F12** (**⌥⌘I** on macOS) to open Verve Console. Select **Elements** to inspect the DOM and computed styles, or use **Network**, **Storage**, **Cache** and **Files** to inspect page resources.

The macOS packages for [Browser 0.2.3](https://github.com/Quorafind/verve/releases/tag/browser-v0.2.3) and [Electron 39.2.0-verve.8](https://github.com/Quorafind/verve/releases/tag/electron-v39.2.0-verve.8) are signed with Developer ID and notarized by Apple. If you downloaded an earlier copy, download the `darwin` archive for your Mac again and verify it against the updated `SHASUMS256.txt`. Files ending in `.bak` are backups from before notarization.

With `verve-browser` on your PATH, open a site or capture the built-in start page offline.

```sh
verve-browser https://verve.rs
verve-browser --check verve://start --web-fonts --screenshot start.png
```

To try the engine without installing anything, [edit HTML, CSS, and JavaScript in the playground](https://verve.rs/#sandbox). It runs a WebAssembly build locally in your current browser.

### Capture a performance or crash report

Open **F12 → Performance** (**Perf** in narrow panels) to see a snapshot of the active tab. Select **Refresh** to update the numbers without reloading the page, or **Copy report** to copy the report.

When a tab stalls or shows **This tab stopped unexpectedly**, copy its report **before reloading**. Press **Ctrl+Shift+P** (**⇧⌘P** on macOS), choose **Library → Copy Feedback Report**, or search for `>feedback` in the command bar. Paste the report into a text editor and review it before sharing. Verve copies it to the clipboard without uploading it. The report omits URLs, page titles, typed text and console output.

The report shows navigation milestones, input and frame delays, completed phases that took at least 50 ms, and any available renderer exit details. To check a public URL twice in a fresh session, save both reports from standard output. This starts a new visit and cannot recover an earlier tab's state.

```sh
verve-browser --check https://example.org/ --web-fonts --feedback --repeat-once > feedback.txt
```

See the [report field guide (Chinese)](docs/browser-feedback.md) and the [changelog](CHANGELOG.md).

### Chrome extensions in Rune

Start `verve-browser` with `--load-extension` and the path to a compatible **Chrome Manifest V2 or V3 extension**. You can use an unpacked folder, a ZIP archive or a CRX file. For example, in PowerShell from the extracted browser directory, replace `my-extension.zip` with your extension's filename.

```powershell
.\verve-browser.exe --load-extension ".\my-extension.zip"
```

Compatibility varies by extension. Tests cover the dynamic theme in [Dark Reader](crates/verve-extensions/tests/darkreader_compat.rs), filtering rules in [uBlock Origin Lite](crates/verve-extensions/tests/ublock_compat.rs) and background startup in [uBlock Origin](crates/verve-extensions/tests/ublock_compat.rs).

## Building from source

Browser and Electron release builds use Rust 1.99.1 for GPUI and Rune frontends. On Linux, install the [system packages used by CI](.github/workflows/browser-release.yml). Run these commands from the repository root.

```sh
cargo build --locked --release -p verve-browser --bin verve-browser --features jit
./target/release/verve-browser https://verve.rs
```

Run `cargo browser-window --demo --cpu --snap target/window.png` for an offline Rune window capture. Developers can still build the standalone `verve-browser-rune` target with `cargo browser-rune`. See the [GUI guide](docs/browser-gui.zh-CN.md) for shared browser controls and window tests.

The default desktop build uses [`renderer-process`](docs/renderer-process.zh-CN.md). Each loaded external document runs in a separate process. If a tab's renderer exits unexpectedly, you can reload the tab and keep its history. You can still build the in-process version explicitly.

## How Verve renders a page

1. **Load and run.** `verve-net` fetches resources. Each tab runs JavaScript in its own isolate using the [Bushtit engine](crates/boa/). JIT builds limit generated code per tab and support `--jitless`.
2. **Style and lay out.** `verve-dom` builds the DOM and applies CSS. `verve-layout` uses Taffy and text shaping to turn styled elements into a display list.
3. **Paint and composite.** `verve-page` coordinates resources and HTML5 media, including MSE. GPUI and Rune share `verve-webview` drawing code and composite layers on the GPU, with software fallback for unsupported devices or effects. `verve-gpu` exposes WebGL 1/2 and WebGPU through wgpu.

The browser can put background tabs to sleep or discard them to free memory. Browser v0.2.0 also preserves scroll position during deferred SVG repaints, tracks gradients across SVG roots, and reuses eligible rounded cards at viewport edges.

## The Verve ecosystem

The CLI and embedded runtime share the browser’s JavaScript engine. Desktop apps also reuse the DOM, layout, and GPU rendering code. The engine combines a bytecode interpreter, a baseline JIT, a Cranelift optimizing JIT, an Immix generational GC, and a persistent bytecode cache.

### JavaScript and TypeScript CLI

Use [`verve`](docs/verve-cli.md) to run scripts, services, and tools from a single executable.

- **Native Node 22 + Web APIs**: CommonJS & ESM interop (`exports`/`imports`, `require(esm)`), Node-API (N-API v10) `.node` native addons, `fs`, `path`, `os`, `crypto` (hashes, HMAC, PBKDF2/HKDF/scrypt, AES, RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519), `zlib` (gzip/deflate/brotli), `stream`, `buffer`, `http`/`https`, `tls` (rustls), `net`, `dgram`, `dns`, `child_process`, `worker_threads`, `vm`, `util`, `assert`, `async_hooks`, `readline`, plus `fetch`, `WebSocket`, Web Streams, WebCrypto, `URL`/`URLPattern`, `Origin`, `MessageChannel`/`BroadcastChannel`, `Blob`/`File`, `Intl`, `WebAssembly` (wasmi), and `indexedDB`.
- **Zero-config TypeScript**: Run `.ts`, `.mts`, and `.cts` directly (in-place type stripping via `oxc` with automatic transform fallback for `enum` / parameter properties).
- **Built-in package installer (`verve install`)**: Install `package.json` dependencies into `node_modules` with `package-lock.json` v3 support and SHA-512 integrity checks — **without Node or npm**, never executing untrusted lifecycle scripts.
- **Zero-trust permission sandbox**: Permissions are enforced by default (`ERR_ACCESS_DENIED`), accepting both Deno flags (`--allow-read`, `--allow-write`, `--allow-net`, `--allow-run`, `-A`) and Node flags (`--permission`, `--allow-fs-read`, `--allow-fs-write`).
- **Fast repeats**: Persistent user-signed bytecode code cache is enabled automatically.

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

### Desktop apps with `@verve/electron`

The `electron` executable runs each document in its own child process of the same binary by default ([`renderer-process`](docs/electron/README.md)), isolating document crashes while keeping the in-process thread model available via `--no-default-features --features jit` as an explicit fallback. Each isolate has its own heap and exchanges messages via structured-clone IPC. See the [compatibility matrix](docs/electron/compat.md) for supported Electron 39 APIs and known gaps.

The browser uses Oxc to compile web scripts and modules directly to Boa bytecode. Electron offers this separately via `oxc-direct` for pages with Node integration disabled and no window or session preload scripts.

A single lightweight executable (including JIT v2 and N-API v10) implementing Electron 39.2.0's APIs (`app`, `BrowserWindow`, `webContents`, `webFrameMain`, `ipcMain`/`ipcRenderer`, `contextBridge`, `preload`, `protocol`, `session`, `net`, `dialog`, `Menu`, `Tray`, `clipboard`, `shell`, `screen`, `nativeTheme`, `nativeImage`, `safeStorage`, `globalShortcut`, `Notification`, `utilityProcess`, Electron fuses, and `.asar` integrity validation).

1. **Direct `.asar` execution (fastest way to try)**:
   ```sh
   ./electron path/to/app.asar
   # Or double-click electron.exe and drag-and-drop any .asar file onto its window.
   ```
2. **npm alias in an Electron project**:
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

## Try the Showcase & Self-Test Packs

Find desktop app and CLI examples in [`examples/showcase/`](examples/showcase/README.md) or download `verve-showcase-pack.zip` from releases that include it.

- **Electron `.asar` packs** include a live IPC benchmark, a CSS-themed dashboard, a 2,000-row scrolling test, a CJK/emoji Markdown editor, and a script to test Verve on a copy of an installed Electron app.
- **Node.js CLI scenarios**: Native `http` + `fetch` REST server, zero-config `.ts`/`.mts`/`.cts` interop, `stream` + `zlib` + `crypto` pipeline, zero-trust sandbox demo, and a side-by-side `verve` vs `node` benchmark runner.

```sh
# Build the .asar showcase packs locally
node examples/showcase/build-packs.mjs --out dist-showcase

# Run all Node.js scenarios
verve run -A examples/showcase/node/run-all.mjs target/release/verve

# Run all Electron .asar scenarios automatically
node examples/showcase/electron/run-all.mjs target/release/electron dist-showcase/electron-asar
```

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

## Build the CLI and desktop runtime

```sh
# Build the standalone Node.js/TypeScript CLI (with JIT v2)
cargo build --locked --release -p verve --bin verve --features jit

# Build the drop-in Electron 39 binary (per-document renderer processes by default, JIT v2 enabled here)
cargo build --locked --release -p verve-gpui --bin electron --features jit

# Fallback Electron build with in-process renderer threads
cargo build --locked --release -p verve-gpui --bin electron --no-default-features --features jit

# Enable direct compilation for eligible web pages in renderer processes
cargo build --locked --release -p verve-gpui --bin electron --features jit,oxc-direct

# Run tests
cargo test --locked
cargo test --locked -p verve-electron
cargo test --locked -p verve-browser
```

### Repository Structure

```text
crates/
  verve/                   Verve core runtime & `verve` CLI (Node 22 + Web APIs, oxc TS, npm installer)
  boa/                     Verve standalone JS engine workspace (JIT v2 T0/T1/T2, boa_heap Immix GC, boa_regex R2 JIT)
  taffy/                   Local block, flexbox, grid and float algorithms used by verve-layout (MIT)
  verve-dom/               Headless DOM, CSS cascade, Canvas 2D (tiny-skia), optional WebGL/WebGPU
  verve-gpu/               Cross-platform wgpu-backed WebGPU & WebGL 1/2 engine
  verve-layout/            Block/Flex/Grid/Float layout (taffy), inline & CJK shaping, DisplayList
  verve-page/              Shared Electron-free page engine glue (layout bridge, images, HTML5 media/MSE)
  verve-webview/           Shared page painting and embeddable GPUI webview
  verve-browser/           Multi-tab browser (`verve-browser`, `verve-browser-rune`, `verve-wpt`)
  verve-napi/              Node-API (N-API v10) native `.node` addon host
  verve-asar/              .asar archive reader, integrity validator & VFS overlay
  verve-electron/          Electron 39 API, Hub, main/renderer isolates & headless test shell
  verve-gpui/              GPUI window shell, display list painter, native menu/tray & `electron` binary
  verve-electron-npm/      @verve/electron npm package templates & dist/asar packagers
examples/showcase/         Ready-to-run Electron (.asar) & Node.js CLI self-test scenarios
docs/                      User guides, compatibility matrix, JIT & architecture docs
```

## Browser, desktop app, and CLI benchmarks

> These measurements apply only to the versions shown. Browser 0.2.4 and Electron 39.2.0-verve.8 require separate benchmarks.

The tables below report **Verve Browser v0.2.0** (per-document `renderer-process` + JIT v2), **Verve Electron** desktop apps, and the **Verve CLI** vs Node.js. See the [browser benchmark guide](scripts/browser-bench/README.md) and [renderer-process measurements](docs/renderer-process-performance.zh-CN.md) for methodology, single-process comparisons, and trade-offs.

### Verve Browser v0.2.0 & Engine Benchmarks (Windows x64, Ryzen 9 7950X, JIT v2 + `renderer-process`)

| Metric / Workload | Result | Notes |
|---|---:|---|
| Shipping `verve-browser.exe` (GPUI, win32-x64) | **54.74 MiB** | Rust 1.99.0 release (`opt-level="s"`), JIT v2 + `renderer-process` |
| Shipping `verve-browser-rune.exe` (Rune, win32-x64) | **77.88 MiB** | Standalone Rune frontend, JIT v2 + `renderer-process` |
| Minimal headless web kernel (`small` profile, win32-x64) | **18.20 MiB** (**7.10 MiB** ZIP) | HTTP(S) + HTML/CSS + JS + layout (`20.15 MiB` / `7.98 MiB` ZIP with PNG) |
| Public GitHub homepage — first visit (median, 3 rounds) | **1,087 ms** commit / **2,637 ms** first text / **5,554 ms** load | Shipping `opt-level="s"` binary, 1280×800, web fonts, 3 processes/round (`4,730 ms` load in paired `opt-level=3` runs) |
| Public GitHub homepage — repeat visit (same process) | **333 ms** commit / **832 ms** first text / **1,984 ms** load | Same-process revisit, peak commit median **518.62 MiB** (`1,718 ms` load in paired `opt-level=3` runs) |
| Offline GitHub DOM/CSS suite (13/13 full-parity checks) | **11.16 ms** width / **2.80 ms** height / **20.74 ms** cross-breakpoint / **0.23 ms** class toggle | 0 full-tree rebuilds; shipping `opt-level="s"` binary |
| 4-tab GPUI desktop windows (`renderer-process` vs single-process) | **−23 to −33 MiB** idle commit / **−29 to −44 MiB** peak commit | Crash isolation with lower desktop commit; cross-process startup/revisit still adds CPU overhead |
| Offline JS framework updates (Boa T2 JIT, paired AB/BA) | **React −34.5%** (`140.31 → 91.86 ms`) / **Hydrate −19.7%–−34.8%** / **Vue −7.6%–−9.1%** | T2 `for...in`, strict read-only `arguments`, `hasOwnProperty` |

### Verve Electron Footprint & Single-Process Baseline (Windows x64 vs Electron 39.8.10)

> Note: `electron v39.2.0-verve.5` enables per-document `renderer-process` by default (**50.89 MiB** single binary on Windows x64, **6.4× smaller** than Electron 39.8.10). The Obsidian 1.9.14, multi-`.asar` startup, and in-process IPC latency tables below are historical **in-process thread baseline** measurements (Rust 1.95) kept separate from per-document process metrics.

| Metric | Verve Electron | Electron 39.8.10 | Difference |
|---|---:|---:|---|
| Runtime binary footprint | **50.89 MiB** (v39.2.0-verve.5, `renderer-process`) / **44.79 MiB** (v2 thread) | 325.63 MiB (74 files) | **6.4×–7.3× smaller** |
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

## Known Limitations (v0.2.1 / v39.2.0-verve.5 / browser v0.2.0)

- **JIT v2 AArch64 codegen**: T1/T2 native code generation currently targets `x86_64`; `aarch64` builds run safely on the T0 interpreter until AArch64 codegen lands.
- **Chromium-only features**: WebRTC, `printToPDF`, `desktopCapturer`, `<webview>`, Widevine/DRM, and Chrome DevTools Protocol remain out of scope (`WebGL 1/2` and `WebGPU` are enabled in `verve-browser` and opt-in via `verve-dom`'s `gpu` feature; use `VERVE_TRACE_STARTUP` and `VERVE_JS_PROFILE` for profiling, see [docs/electron/perf.md](docs/electron/perf.md)).
- **Encrypted private-key PEMs / PKCS#12 (`.pfx`)**: `node:crypto` & WebCrypto cover symmetric (AES/HMAC/PBKDF2/HKDF/scrypt) and asymmetric (RSA, ECDSA/ECDH P-256/P-384, Ed25519, X25519, X.509 public-key extraction) algorithms on unencrypted PEM/DER/JWK keys; passphrase-encrypted PEMs and `.pfx` containers are not yet supported.

For the full real-app gap list and compatibility tracking, see [docs/electron/compat.md](docs/electron/compat.md).

---

## Contributing & License

Contributions, bug reports, and real-app compatibility reports are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

Dual-licensed under **[MIT](LICENSE-MIT)** OR **[Apache-2.0](LICENSE-APACHE)**, at your option.

## Friends

- [LINUX DO](https://linux.do/)
