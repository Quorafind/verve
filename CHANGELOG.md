# Changelog

All notable changes to **Verve** (`verve` CLI, Verve `electron` runtime, and `verve-browser`) are documented in this file.

---

## [browser v0.2.2 / electron v39.2.0-verve.7] — 2026-12-30

### English

- **Browser** adds online and offline Windows installers, registers Verve as a default browser candidate, and lets users copy page screenshots and snapshot paths.
- **Web compatibility** improves frame input and focus, event retargeting across closed shadow roots, navigation headers and resource timing. Workers support transferable buffers and message ports, plus module loading from blob URLs.
- **JavaScript and rendering** use Oxc direct compilation for browser scripts and modules, defer function compilation, and reuse CSS `:has()` results with targeted invalidation. Repeated class writes preserve mutation notifications. Expired console commands are skipped before execution.
- **Electron** keeps one renderer process per document by default. Optional `oxc-direct` applies to web pages with Node integration disabled and no window or session preloads. The [packaging guide](docs/electron/README.md) covers thread fallback, resource pressure and hidden windows.

### 简体中文

- **浏览器**新增 Windows 在线和离线安装程序，可将 Verve 注册为默认浏览器候选项。支持复制网页截图和快照路径。
- **网页兼容性**改进了框架内的输入和焦点、封闭 Shadow DOM 的事件重定向、导航请求头与资源计时。Worker 支持转移缓冲区和消息端口，以及从 Blob URL 加载模块。
- **JavaScript 与渲染**在浏览器中使用 Oxc 直编网页脚本和模块，延迟编译函数。CSS `:has()` 可复用匹配结果，并按变更范围使缓存失效。重复写入相同的类名仍会触发变更通知。控制台在执行前跳过已超时的排队命令。
- **Electron** 默认继续为每份文档启动独立渲染进程。可选的 `oxc-direct` 仅适用于关闭 Node 集成且没有窗口或会话预加载脚本的网页。[打包指南](docs/electron/README.md) 补充了线程回退、资源压力和隐藏窗口的验证方法。

---

## [browser v0.2.0 / electron v39.2.0-verve.5] — 2026-12-29

Major architecture, multi-process isolation, frontend, and JIT v2 performance release across **Verve Browser** (GPUI six-platform + Rune Windows x64) and **Verve Electron** (`v39.2.0-verve.5`).

### Per-Document Renderer Processes & Native Frontends (`verve-browser`, `verve-electron`, `verve-gpui`, `verve-browser-components`)
- **Default per-document renderer processes (`renderer-process`)**: Both `verve-browser` (GPUI and Rune) and `electron` (`verve-gpui`) now run each loaded document in its own child process of the same executable by default for crash isolation (not an OS permission sandbox). In-process renderer threads remain available via explicit compile-time flags (`--no-default-features --features ...`) as a fallback.
- **Verve Browser Rune (Windows x64)**: Published alongside the six-platform GPUI browser (`verve-browser-rune-v0.2.0-win32-x64.zip`) with shared browser chrome, `renderer-process`, JIT v2, and headless `--demo --cpu --snap` verification.
- **Shared Windows system heap reclamation**: Windows `renderer-process` builds of both `verve-browser` and `electron` reuse `verve_browser::system_heap::init` (system heap + throttled `HeapOptimizeResources`) instead of per-process mimalloc arenas, significantly curbing multi-document private commit on Windows while reducing `electron.exe` to **50.89 MiB**.
- **Dockable browser chrome & optional Electron components**: Added `verve-browser-components` for dragging browser chrome between left, top, and right docks (`Ctrl+Shift+U`) and opt-in embedding inside Electron windows (`browser-components` feature, `examples/showcase/electron/06-browser-components`).
- **Windows app identity**: Embedded `VERSIONINFO` in `verve-browser`, `verve-browser-rune`, and `verve-console` from `Cargo.toml` so the taskbar hover header, Alt+Tab, Task Manager, and file properties show **Verve Browser**.

### JS Engine, GC, Rendering & Modular Architecture (`crates/boa`, `crates/verve`, `verve-dom`, `verve-layout`, `verve-page`, `verve-webview`)
- **Boa T2 JIT & GC breakthroughs**: Added T2 compilation for `for...in` (enum-cache loop), top-level strict-mode read-only `arguments` virtualization, `hasOwnProperty` / `Object.hasOwn` fast paths, `Op::TestShapeDynamic`, and `GetLocator`/`SetNameByLocator`; hardened `FeedbackVector::record_native_call_receiver` with `cell_is_function` guards against polymorphic native-call feedback assertions; merged `collect_gc` full-heap scans from 6–7 passes to 3 and added heavy-frame GC sweep deferral; switched Boa common strings to a read-only index and deferred megamorphic table allocation until first write.
- **DOM, CSS & paint improvements**: Switched common DOM event attributes to static accessors (−3,374 allocations / −108 KiB per empty document init); added compile-time bucketed CSS syntax lookup; implemented VRP9 adjacent-row tile delta compression and transparent window projection for Electron; preserved resolved scroll offsets on deferred SVG repaints; added dependency-tracked SVG gradient repaints; kept eligible viewport-edge rounded cards cached across scroll reversals; skipped style invalidation on same-value ARIA/data writes while preserving observers; froze hidden tabs and trimmed transient caches.
- **Compile-time Web/Node split & virtual workspace**: Separated `node` host modules from web-only builds (`Runtime::new_web()`), added modular browser Cargo features and a `small` release profile (**18.20 MiB** minimal web kernel / **7.10 MiB** ZIP, or **20.15 MiB** / **7.98 MiB** ZIP with PNG), and relocated the root `verve` crate into `crates/verve/` under a pure virtual workspace.

### Benchmarks (Windows x64, Ryzen 9 7950X, Rust 1.99.0/1.101.0, JIT v2 + `renderer-process`)
- **Shipping Binary Sizes (win32-x64)**: `verve-browser.exe` **54.74 MiB** (57,398,272 B), `verve-browser-rune.exe` **77.88 MiB** (81,662,976 B), `electron.exe` **50.89 MiB** (53,358,080 B, **6.4× smaller** than Electron 39.8.10's 325.63 MiB).
- **Public GitHub Homepage (`release-v020-final`, shipping `opt-level="s"` binary, 3 rounds × first/repeat, 1280×800, web fonts, 3 processes/round)**:
  - First visit median: commit **1,087 ms**, first text **2,637 ms**, load **5,554 ms**, large text **8,505 ms** (paired `opt-level=3` v19 vs v18: load **4,730 ms** vs 5,642 ms, large text **6,710 ms** vs 7,247 ms).
  - Repeat visit (same process) median: commit **333 ms**, first text **832 ms**, load **1,984 ms**, large text **4,937 ms** (paired `opt-level=3` v19: load **1,718 ms**, large text **4,082 ms**).
  - Process-tree peak commit median: **518.62 MiB** (in 4-tab GPUI desktop windows, process isolation lowers idle commit by **23–33 MiB** and peak commit by **29–44 MiB**, while cross-process startup/revisit still adds CPU overhead; see `docs/renderer-process-performance.zh-CN.md`).
- **Fixed Offline GitHub DOM & CSS Suite (13/13 full checks passed, 0 full-tree rebuilds, shipping `opt-level="s"` binary)**: width resize **11.16 ms**, height **2.80 ms**, both **11.02 ms**, cross-breakpoint **20.74 ms**, class toggle **0.23 ms**, paint-only **1.24 ms**, geometry mutation **2.71 ms**.
- **Offline JS Framework Updates (Boa T2 JIT, paired AB/BA)**: React **−34.5%** (`140.31 → 91.86 ms`, P95 **−27.5%**), Hydrate **−19.7% to −34.8%**, Vue **−7.6% to −9.1%**.

---

**中文摘要**：`browser v0.2.0`（GPUI 六平台 + Rune Windows x64）与 `electron v39.2.0-verve.5` 同步默认启用每文档独立渲染进程（`renderer-process`，进程内单进程线程保留为显式编译回退选项），两端 Windows 独立进程版共用系统堆回收使 `electron.exe` 体积降至 **50.89 MiB** 并大幅压低多窗专用提交内存；新增 `verve-browser-components` 可拖拽停靠布局与 Windows **Verve Browser** 应用名；Boa T2 JIT 打通 `for...in`、只读 `arguments` 与 `hasOwnProperty`（离线 React 更新提速 **34.5%**、Hydrate **19.7%–34.8%**、Vue **7.6%–9.1%**），修复多态原生函数反馈断言回归并合并 GC 扫描；完成 Web/Node 编译期拆分（`small` 最小网页内核 **18.20 MiB** / ZIP **7.10 MiB**）与 `crates/verve/` 纯虚拟工作区迁移。

---

## [v0.2.1 / electron v39.2.0-verve.4 / browser v0.1.5] — 2026-12-25

Cross-product release bringing substantial JS engine, JIT v2, and CLI standard library throughput gains alongside CSS Grid baseline alignment, vertical grid writing modes, CSS Values 5 `if()`, and CJK `text-spacing-trim` typography.

### JS Engine & JIT v2 (`boa/*`, `verve`)
- **Built-in hot paths**: Added reusable `JSON.parse` reader state with speculative raw-key matching and 8-byte SWAR scanning, flat span scanning with stateful T2 callback batching for `RegExp.prototype.replace`, fast `Array.from({ length }, mapFn)` mapping, compact 24-byte `OrderedMap` entries with single-probe `HashTable::entry()` insertion, and per-thread large Latin-1 `SequenceString` pooling.
- **Compiler & GC optimizations**: Added inline `old -> old` edge filtering in MIR generational write barriers, extended scalar replacement of aggregates (SRA) to dominated inner loops, inlined integer and Latin-1 `ToNumber`, added `FastRegExtra::EnvAndThis` register calling with loop-invariant pointer caching, shared representative `FeedbackVector`s across sibling closures, omitted dead generic safepoints on closed megamorphic caches, tightened inlining budgets, and scaled background T2 compilation to 4 worker threads.
- **Standalone engine workspace**: Decoupled the `boa/` engine sub-workspace metadata and repository history cleanly from upstream Boa.

### CLI Runtime & Node Built-ins (`verve`)
- **Real OS memory telemetry**: Replaced static placeholder numbers in `process.memoryUsage()`, `process.memoryUsage.rss()`, `process.resourceUsage()`, and diagnostic reports with live OS working-set and `boa_heap` GC counters across Windows, Linux, and macOS.
- **Standard library throughput**: Eliminated redundant zero-initialization and added temporary buffer pooling across `Buffer` base64/hex codecs, `TextEncoder`, `TextDecoder`, and symmetric `node:crypto` helpers; added lookup-table parsing and fast cell construction for ASCII `URL`s.
- **Benchmarks vs Node.js v22.21.1 (Windows x64, median of 5 runs)**:
  - **Showcase**: Cold start **32.7 ms** vs 101.1 ms (**3.1× faster**), Crypto+Gzip **0.71 ms** vs 1.93 ms (**2.7× faster**), RSS **29.6 MiB** vs 53.3 MiB (**44.5% less RAM**), JSON 10k **6.56 ms** vs 6.42 ms.
  - **P60 JS Throughput (8/14 faster than Node.js)**: `oo` **1.0** vs 2.1 ms, `sort` **86.9** vs 166.0 ms, `regex` **0.8** vs 1.3 ms, `closure` **15.7** vs 18.5 ms, `json` **107.2** vs 124.6 ms, `tokenize` **2.5** vs 2.9 ms, `fib` **4.5** vs 5.2 ms, `mapset` **3.1** vs 3.2 ms.
  - **Classic**: `splay` **8.7** vs 11.8 ms (**1.36× faster** than V8); `navierstokes` **4.5** vs 3.9 ms; `raytrace` **19.6** ms (1.86× faster than prior build); `deltablue` **50.0** ms (2.65× faster than prior build).

### CSS, Layout & Typography (`verve-dom`, `verve-layout`, `verve-webview`, `patches/taffy`)
- **CSS Values 5 & alignment**: Added computed-value `if()` conditional substitution and `safe` alignment fallback behavior.
- **CSS Grid baseline & vertical writing modes**: Implemented first/last baseline sharing groups and container baseline export without polluting CSSOM margins, plus full `vertical-rl`, `vertical-lr`, and `sideways-lr` Grid track sizing, placement, and logical-to-physical axis transposition with isolated layout caches.
- **CJK `text-spacing-trim`**: Added OpenType `GPOS`/`GSUB` `halt` and `vhal` table parsing in `verve-webview` (with DirectWrite font-table access on Windows and web-font parsing on all platforms) and CSS Text 4 `text-spacing-trim` trimming across fullwidth CJK punctuation runs and line edges.

### Verve Electron & Verve Browser (`electron v39.2.0-verve.4`, `browser v0.1.5`)
- **Electron v39.2.0-verve.4**: Consolidates the full CSS WPT 80.3%+ compliance leap, Grid baseline/vertical writing modes, `text-spacing-trim`, GPUI 0.3 migration, halved video playback RAM, and all JS engine / JIT v2 throughput gains since `v39.2.0-verve.3`.
- **Browser v0.1.5**: Ships the new CSS `if()`, `safe` alignment, Grid baseline/vertical writing modes, `text-spacing-trim`, and JS/JIT v2 performance gains on top of the Arc-style browser chrome.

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
- **DOM, layout & preload fast paths**: HTML string interning, cousin style sharing, O(subtree) incremental layout, lazy `NodeList`, faster selector/restyle hot paths, reduced layout/paint allocations, and preload improvements.

### JS Engine & Runtime Throughput (`boa_engine`, `boa_jit`, `verve`)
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
- **JIT v2 & parser throughput**: Background T2 Cranelift compilation, lazy zero-AST PreParser, zero-copy UTF-8 lexer, fast `structuredClone`, SSE2 `TextEncoder.encodeInto`, zero-copy WebAssembly memory, proxy-free N-API callbacks, and persistent disk bytecode code cache in `verve-browser`.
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
