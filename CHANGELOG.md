# Changelog

All notable changes to **Verve** (`verve` CLI, Verve `electron` runtime, and `verve-browser`) are documented in this file.

---

## [browser v0.1.4] — 2026-12-25

Arc-style browser chrome redesign and another CSS compatibility batch across the DOM, layout, and Taffy layers.

### CSS Compatibility (`verve-dom`, `verve-layout`, `patches/taffy`)
- **CSS Values & parsing**: Added typed `attr()`, `calc-size()`, palette-color functions, extended `text-transform` mappings, selector attribute namespaces and case handling, and expanded math serialization and validation.
- **Animations & interpolation**: Split animation lifecycle events, improved keyword-aware interpolation and discrete transitions, preserved script keyframes for context refresh, and added grid interpolation support.
- **Layout**: Extended grid, sizing, inline, table, and flexbox behavior for the new CSS value paths and synchronized the corresponding patched Taffy style and layout primitives.

### Browser UI (`verve-browser`)
- Reworked the browser chrome into dedicated UI modules with Arc-style tabs, toolbar, titlebar, start page, and theme tokens.
- Added light/dark appearance tracking, client-side window decorations on Linux, tab number shortcuts, and the themed built-in start page.

---

## [browser v0.1.3] — 2026-12-24

CSS standards compliance leap to **80.3%** across 17 core W3C WPT suites with zero performance regression.

### CSS Standards & W3C WPT Compliance (`verve-dom`, `verve-layout`)
- **W3C WPT milestone (67.6% → 80.3%, +12,107 subtests)**: Across the 17 core CSS specs (3,804 testharness files), passing subtests increased from **60,038/88,783 (67.6%) → 72,145/89,849 (80.3%)** with **1,930 all-pass files (+216)** and zero negative group deltas (`css-fonts` **+2,480**, `css-grid` **+2,061**, `css-transforms` **+1,533**, `css-sizing` **+1,250**, `css-values` **+1,126**, `css-text` **+945**, `css-flexbox` **+902**, `css-transitions` **+877**, `css-box` **+386**, `css-position` **+263**, `css-animations` **+219**, `cssom` **+37**, `css-color` **+16**, `css-variables` **+10**).
- **CSS Transitions & Web Animations**: Fixed transition trigger, reversal, interruption, and `CSSTransition.finish()` + `play()` rewind semantics; implemented Web Animations `composite: add | accumulate`, W3C CSS Transforms 1 §16 same-family interpolation with 4×4 3D matrix decomposition & quaternion SLERP, and synchronous Web Animations overlay updates (`sync_overlay`) for layout-resolved properties.
- **CSS Values 4/5 & CSSOM Shorthands**: Added scientific notation & math-function validation, specified-value math simplification, embedded `calc()` folding, and CSS Values 5 `<position>` mappings across all 6 writing modes; implemented full CSSOM shorthand expansion & reverse serialization (including `font` 12-reset-subproperty prevention), batched single-`MutationRecord` inline `style` mutations, and `var()` shorthand re-expansion.
- **Orthogonal Vertical Writing Modes, Replaced Sizing & `contain-intrinsic-size`**: Added vertical writing-mode `Ifc` axis swapping (`orthogonal-positioned-grid-descendants` **1,600/1,600**), vertical × RTL Flexbox physical-axis mapping (`position-absolute-013` **432/432**), `<canvas>` natural dimensions & `aspect-ratio` (including `border-box`) constraint transfer (`replaced-element-043` **180/180**), strict `<svg>` absolute-length natural size parsing (`svg-intrinsic-size-012` **120/120**), and `contain: size | inline-size`, `content-visibility: hidden`, & `contain-intrinsic-size` (with `auto` Last Remembered Size).
- **Performance**: O(1) first-byte `is_plain_inherited` and CSSOM shorthand dispatch plus zero-growth `BoxProps`/`Ifc` bit flags improved cascade benchmarks by **15.6–15.8%** (`bench_c1_revert_2000_rows` 13.53 → 11.42 ms; `bench_c1_sibling_cards` 24.76 → 20.85 ms) with zero regression on DOM bindings and layout benchmarks.

---

## [browser v0.1.2] — 2026-12-24

Milestone CSS standards compliance, browser architecture, and JIT v2 throughput release.

### CSS Standards & W3C WPT Compliance (`verve-dom`, `verve-layout`, `verve-webview`, `patches/taffy`)
- **W3C WPT milestone**: Across 17 core CSS specs (3,804 testharness files), passing subtests rose from **52,232/88,589 (59.0%) → 60,038/88,783 (67.6%, +7,806 subtests)** with **1,714 all-pass files (+237)** and **0 crashes/hangs** (`cssom` **92.3%**, `css-color` **97.7%**, `selectors` **87.7%**, `css-sizing` **67.7%**, `css-transitions` **65.3%**, `css-grid` **+2,715**). Pixel-accurate WPT reftests across 5 core suites jumped from **459/816 (56.2%) → 527/816 (64.6%, +68)** (`css-box` 0.0% → 61.9%, `css-cascade` 35.6% → 77.8%, `css-color` 74.5% → 80.7%).
- **Float, Table, Grid & Box Layout**: Per-line float wrapping around right/left floats and `shape-outside` (`circle()`/`ellipse()`/`polygon()`/`inset()` + `shape-margin`); CSS 2.1 `border-collapse: collapse`, `<col>`/`<colgroup>` widths & backgrounds, `empty-cells: hide`, `table-caption` independent wrapper box, `table-layout: fixed` first-row sizing & equal column distribution, and `display: contents` inside tables; Grid `abspos` descendants (containing-block grid areas + inline static positioning), `repeat()` named lines, `calc()` tracks, and `grid` shorthand; CSS Sizing 3/4 `stretch` / `-webkit-fill-available`, `fit-content(<len-pct>)`, `aspect-ratio: <ratio> auto`, extended layout-time math (`abs`/`sign`/`round`/`mod`/`rem`/`hypot`), and CSS Box 4 `margin-trim`.
- **CSSOM, Cascade & Queries**: Post-layout CSSOM resolved values (`width`/`height`, `margin-*`/`padding-*`, `relative`/`absolute`/`fixed`/`sticky` insets against scroll containers, `transform: matrix(...)`, `transform-origin`, `grid-template-columns/rows`, and `::before`/`::after` pseudo-elements), CSS Display 3 §2.7 blockification, stylesheet parse-time color/grammar validation, `all` shorthand, canonical `url("...")` / `grid-template-areas` serialization, implicit `@scope`, `@container style(--*)` Style Queries, and layout-driven `@container` size feedback.
- **Typography, Multi-column, Painting & Web Animations**: `column-span: all` & `column-rule`, `text-wrap: nowrap|balance|pretty`, `::first-line`, unprefixed `line-clamp`, `white-space-collapse`, `text-indent: hanging|each-line`, `tab-size`, `border-image-width`/`outset`/`repeat`, software-screenshot wavy text decorations, `@property` typed interpolation, synchronous `getAnimations()`, standard `AnimationEffect` / `KeyframeEffect` API, WebIDL `AnimationEvent`/`TransitionEvent` coercion, overshooting easing extrapolation, and canonical shadow/3D-transform interpolation.

### Browser Performance & Rendering (`verve-dom`, `verve-layout`, `verve-page`, `verve-webview`, `verve-browser`)
- **Four optimization pillars & Phase 2**: HTML string interning, cousin style sharing, O(subtree) incremental layout, lazy `NodeList`, faster selector/restyle hot paths, reduced layout/paint allocations, and preload improvements.

### JS Engine & Runtime Throughput — Rounds 4–7 (`boa_engine`, `boa_jit`, `verve`)
- **JIT v2 & Immix GC**: OSR (On-Stack Replacement), polymorphic SFI inlining, Immix young pool, `for..of` native trampoline, inline `String.slice` / `indexOf` / `includes`, TLAB array growth, small-dict fast lookup, and fast-mode `Buffer.prototype` / `Buffer.length` (286.9× faster), `FastAsciiUrl`, and fast `EventEmitter.emit` / `PassThrough` streams.

---

## [electron v39.2.0-verve.3 / browser v0.1.1] — 2026-12-10

Major browser and Electron performance, networking, rendering, and engine stability release.

### Networking, Streaming & First-Paint Performance (`verve-net`, `verve-dom`, `verve-browser`, `verve-electron`)
- **Shared browser network service (`verve-net`)**: Process-wide connection pool with **HTTP/2 multiplexing**, 300 ms secure-session coalescing, read-ahead streaming (512 KB pushed), and top-level-site-partitioned HTTP caching (64 MiB memory + optional disk cache).
- **Streaming HTML parser & speculative Preload Scanner**: Streams top-level HTML as chunks arrive and looks ahead past blocking `<script>` tags to fetch upcoming stylesheets and scripts in parallel, eliminating 5–11-stage serial waterfalls (cutting real-world cold loads by 260–540 ms on Baidu, 163, Bing, and Bilibili).
- **Zero-flash navigation & responsive first paint**: Suppresses blank `about:blank` frames prior to document commit, keeps previous frames visible across in-page navigations, tightens paint-hold coalescing (`200 ms` arriving / `1.5 s` blocking-sheet ceiling), pre-decodes images during paint hold, and eliminates loading-bar viewport jitter.
- **Async CSS `<link>` & dynamic `import()`**: Supports `rel="preload" as="style"` / `media="print" onload="this.media='all'"` patterns, `<link rel="modulepreload">`, and async network `import(expr)` module graphs.

### Image Pipeline & GPU Rendering (`verve-page`, `verve-layout`, `verve-webview`)
- **Parallel image decoding & `opt-level = 3` codecs**: Multi-threaded decode pool with `images_generation` dirty tracking, `opt-level = 3` for image codecs and `tiny-skia` in release builds, and GPU-side sampling for cover images (`<= 512×512`) instead of redundant CPU downscaling.
- **GPU fast paths & viewport-decoupled offscreen caching**: Extends GPU rounded-clip fast paths to overflowing cover cards, single-corner clips, flattened opacity/transform groups, and live `<video>` PIP containers; renders square outer box-shadows via 4 GPU strips; decouples modest offscreen effect bakes from viewport clipping so scrolling no longer triggers per-frame CPU re-bakes; collapses `1×N`/`N×1` seamless tiled backgrounds into a single stretched quad.
- **Incremental DOM, CSS & layout**: Added sibling style sharing, COW inherited styles, isolated subtree incremental relayout (`Step::Subtree`), intrinsic image-size fast path, and segmented spatial hit-testing.

### JS Engine, JIT v2 & Host Hardening (`verve`, `boa_engine`, `verve-electron`, `verve-browser`)
- **JIT v2 & parser throughput (O20–O23b, P1–P2, E1–E2, H1–H1c)**: Background T2 Cranelift compilation, lazy zero-AST PreParser, zero-copy UTF-8 lexer, fast `structuredClone`, SSE2 `TextEncoder.encodeInto`, zero-copy WebAssembly memory, proxy-free N-API callbacks, and persistent disk bytecode code cache in `verve-browser`.
- **Node.js & Web Streams compatibility**: Added `crypto.X509Certificate`, `stream.Readable` / `Writable` / `Duplex` `toWeb()` & `fromWeb()` interop, `fs` read/write support for standard file descriptors (`0`/`1`/`2`), inherited executable permissions for self-spawned `child_process`, and spec-compliant handled rejection marking on Web Streams.
- **Correctness fixes**: Eliminated mixed-type strict-equality JIT deoptimization loops, drained background JIT compiles before GC, cleared dead register call slots so N-API external Buffers collect reliably, added COW Scope forking for sloppy direct `eval`, and guarded `String.prototype.replace` substitution against OOM allocation aborts (1,483/1,483 `test262` staging passing with 0 panics).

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
