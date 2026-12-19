# Binary size

<!-- size-baseline verve 35812352 -->

`scripts/size-report.ps1` / `.sh` build one configuration and print its size against the
baseline marked above (the pre-P01 release `verve.exe`, 35,812,352 bytes, no profile at all).
Every PR that adds a dependency pastes its output.

All numbers: Windows x64, Rust 1.95, `cargo build --release --bin verve`, stripped `.exe`,
measured 2026-11-02. "Core" means the `verve` bin with the feature set named; no GPUI yet.

## Where the bytes are

`cargo bloat --release --crates` on the default features (`.text` 14.6 MiB of a 20.2 MiB file; the
rest is mostly `.rdata`, 4.4 MiB, and `.pdata`, 0.6 MiB):

| crate | .text | | crate | .text |
|---|---|---|---|---|
| boa_engine | 3.1 MiB | | oxc_* (all) | ~1.1 MiB |
| verve | 2.6 MiB | | brotli (encoder) | 316 KiB |
| std | 2.4 MiB | | hickory/tokio/futures | ~320 KiB |
| boa_parser | 1.5 MiB | | rustls | 397 KiB |
| boa_ast | 459 KiB | | regress | 251 KiB |
| wasmi + wasmparser | ~720 KiB | | x509-parser | 66 KiB |

## Feature switches

Default features are unchanged in behaviour: `npm, typescript, wasm, dns-records, x509, brotli`.
Sizes are `.text` from the table above (the whole-binary deltas are in the next sections).
Switched off, the API still exists where Node/Electron code probes for it and says
`ERR_NOT_SUPPORTED` / `ENOSYS`.

| feature | drops | .text saved | when off |
|---|---|---|---|
| `typescript` | oxc_* | ~1.1 MiB | `module.stripTypeScriptTypes` throws `ERR_NOT_SUPPORTED` |
| `wasm` | wasmi, wasmparser | ~0.7 MiB | no `WebAssembly` global |
| `dns-records` | hickory-resolver, tokio | ~0.3 MiB | `resolve4/6/Txt/Srv` fail `ENOSYS`; `lookup` stays |
| `x509` | x509-parser | ~66 KiB | `getPeerCertificate` has `raw` and fingerprints only; hostname check falls back to `subjectaltname` text; `new crypto.X509Certificate` throws `ERR_NOT_SUPPORTED` |
| `brotli` | brotli encoder | ~0.3 MiB | `zlib.brotliCompress*` throws `ERR_NOT_SUPPORTED`; decoding (`fetch` `br`) stays |
| `npm` | ureq, tar | small (not in top 45) | no installer |
| `jit` (off by default) | adds Cranelift | **+5.9 MB** whole binary | see below |

`intl-full` from the brief was not made: `src/intl/` is 81 KB of source and Boa is built without
its own `intl`, so there is no big table to switch off.

## Profile comparison

Core with the Electron feature set (`--no-default-features --features wasm`), one build each.
Speed: `verve run bench.js`, a script of `fib(27)`, 200k object-key updates, a
300k-element `sort` with a comparator, a 50k-character string build and a regex replace, wall time
by `Date.now()` in the script, three runs each (interpreter, JIT off).

| configuration | size | time |
|---|---|---|
| everything opt-level 3 (`package."*"` = 3) | 20.76 MB | 858-888 ms |
| `*` = "s", verve = 3 (first draft) | 20.38 MB | 841-854 ms |
| `*` = "s", Boa crates "s" | 18.50 MB | 1037-1085 ms (+24%, rejected) |
| **`*` and verve = "s", Boa/regress/wasmi/cranelift 3 (chosen)** | **17.77 MB** | 886-905 ms (+5%) |

The dependencies at "s" instead of 3 save only 0.4 MB, but Verve's own glue at "s" saves 2.6 MB for
about 5% on a benchmark that is mostly Boa. Boa at "s" costs a quarter of the speed, so it stays 3.
The limit was 10%.

Other profile settings: `lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`; `panic` stays
`unwind` (isolates `catch_unwind`). `[profile.dist]` inherits release.

## JIT

| | size | `examples`-style loop, 20k calls of a 1000-iteration function |
|---|---|---|
| Electron set | 17.77 MB (20.38 MB at the first draft) | ~790 ms |
| + `jit` | 26.31 MB at the first draft | ~97 ms |

The JIT is 5.9 MB for 8x on hot numeric loops. The user decided on 2026-11-02 that `electron` ships with it,
under a 34 MB cap (README, "目标").

### `electron.exe` (`P63`, measured 2026-11-03)

`cargo build --release -p verve-gpui --bin electron`, Windows x64, stripped, Rust 1.95,
`CARGO_BUILD_JOBS=6`. `scripts/size-report.sh` builds only the root `verve` package and has no
`-p`, so the two binaries were built directly and measured with `wc -c`.

| build | bytes | MiB |
|---|---|---|
| `electron.exe`, no `jit` | 27,602,944 | 26.32 |
| `electron.exe`, `--features jit` | 32,971,264 | 31.44 |
| difference | +5,368,320 | **+5.12** |

The `jit` feature adds 5,368,320 bytes here — 5.12 MiB, which is 5.37 MB in the other unit —
against the 5.9 MB it added to the core table above. In the same unit the two are close (5.37 MB
against 5.9 MB) but not equal, and why they differ was not measured. Cranelift is in the JIT
build only: 81 `cranelift` and 21 `regalloc2` occurrences in the image, and none in the other.

The environment variables are built with the feature too, so they say which build is which:
`VERVE_JIT_THRESHOLD` and `BOA_JIT_THRESHOLD` once each, and `VERVE_JIT` and `BOA_JIT` once each
as a whole literal (a search finds each of those twice, the second hit being the prefix inside the
`_THRESHOLD` name). The build without the feature has none of the four: the only reader,
`jit_from_env`, is `#[cfg(feature = "jit")]`.

The build without the feature is the binary it was before this package: 27,602,944 bytes, the
same length as the build taken before the change, and the two images differ in 12 bytes only —
the PE `TimeDateStamp` at 128 (and the copy of it in the debug directory at 23,319,824), and the
first 8 bytes of the `RSDS` CodeView GUID at 23,319,852. That is the linker's own stamping, not a
code change: building the same unchanged tree twice in a row gives a pair of images that differ in
exactly those 12 bytes and nowhere else. Everything else is byte for byte identical, so the
feature costs nothing when it is off.

### Iterators without result objects (`P70`, measured 2026-11-04)

`verve.exe` built by `cargo build --release --features jit --bin verve` (default features plus
`jit`), the tree before the package against the tree after it: 27,097,600 bytes to 27,106,816, which
is +9,216 bytes (+9.0 KiB, +0.03 %). The build without the `jit` feature was not measured; its share
is the interpreter's half (the stepper and the in-place handlers), the three fast helpers and their
compiler cases being `jit` only.

## Summary

| step | verve.exe |
|---|---|
| baseline (no profile, default features, no GPUI) | 35.81 MB |
| first-draft profile (opt 3), default features | 24.02 MB |
| first-draft profile (opt 3), Electron set | 20.38 MB |
| **final profile, Electron set (`wasm` only)** | **17.77 MB** |
| final profile, default features | ~21.2 MB (from cargo-bloat's build, not the stripped binary) |

Recommended Electron combination for the core: `--no-default-features --features wasm`
(`jit` per P42). 17.77 MB is above the 14 MB core target of the brief; against the plan's budget
(core <= 10 MB, GPUI 6, rest 4) the core is 7.8 MB over, so the budget table needs revisiting
once GPUI is measured. Candidates still open: `wasm` off (-0.7 MB), the 4.4 MiB `.rdata`
(not attributed; panic locations and string tables), `std` at 2.4 MiB, `opt-level = "z"`,
and loading rarely used Node modules on demand.

## P71: rope strings

`electron/p71-rope-strings`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
27,104,256 bytes against 27,097,600 for `docs/electron-plan` `05f26157` built the same way, +6,656 bytes (+0.02 %): a fifth
string kind in `boa_string` and a changed `JsValue::add`. A rope node is 88 bytes (`size_of::<RopeString>()`, measured), 24
more than a `SequenceString` header.

## P72: typed-array `length` site cache

`electron/p72-jit-typed-length`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
27,105,792 bytes against 27,104,256 for `docs/electron-plan` `345f1645` built the same way, +1,536 bytes (+0.006 %): a module of
about 130 lines in `vm/jit/` and a helper that takes the access's site.

## P74: string follow-ups

`electron/p74-string-followups`: `cargo build --release --features jit --bin verve` (not stripped by `size-report`) is 26,700,800 bytes
against 26,672,128 for `docs/electron-plan` `c91b2938` built the same way, +28,672 bytes (+0.11 %): a table of 256 one-character
`StaticString`s for string iteration (+22,528 with the iterator change; the table is 256 × 72 bytes), the `int32` concatenation
(+3,584) and the rope buffer (+2,560). A rope node is 96 bytes now (`size_of::<RopeString>()`), 8 more than P71's, for the third
state (`Appended`) it needs a tag for.

## P69: calls and construction

`electron/p69-call-cost`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
26,673,664 bytes against 26,672,128 for `docs/electron-plan` `c91b2938` built the same way, +1,536 bytes (+0.006 %): a few
branches in `function_construct`, `prepare` and the class compiler, and one field in the `Vm`.

## P78: the cache for a creating assignment

`electron/p78-constructor-initial-shape`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
26,713,600 bytes against 26,702,848 for `docs/electron-plan` `c28e026c` built the same way, +10,752 bytes (+0.04 %): `vm/inline_cache/add.rs`
(about 230 lines), a few branches in `SetPropertyByName` and its compiled helper, and 40 bytes more in each `InlineCache` (the `AddCache`).

## P76: typed-array elements in compiled code

`electron/p76-jit-typed-elements`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
26,756,608 bytes against 26,717,696 for `docs/electron-plan` `0cc1fa94` built the same way, +38,912 bytes (+0.146 %): the typed path of
`GetPropertyByValue` and `SetPropertyByValue` in the compiler (`compiler/typed.rs`) and the layout probe (`typed_elements.rs`).

## P83: UTF-16 rope appends

`electron/p83-utf16-rope-appends`: `cargo build --release --features jit --bin verve` (not stripped, not the `size-report` build) is
26,759,680 bytes against 26,756,608 for `docs/electron-plan` `2cb3f702` built the same way, +3,072 bytes (+0.011 %): the `AppendedWide`
state and the widening path in `RopeString::append_short`. A rope node keeps its size (the new state holds the same two fields as
`Appended`).

## P10: the launcher and the `app` lifecycle

`electron/p10-split`: `cargo build --release -p verve-gpui --bin electron --features jit` is 33,144,832 bytes against 32,822,272 for
`docs/electron-plan` `4250aaa1` built the same way, +322,560 bytes (+0.98 %); 0.86 MB is left under the 34 MB cap. The first
measurement of the package, before the review's fixes, was 33,238,016 (+415,744); deduplicating the registry, command-line and
user-agent code and moving the manifest reading into one place took 93 KB of it.

Where it is (`cargo bloat --release --crates`, `.text`; the rest of the growth is `.rdata`, `.pdata` and relocations, which
`cargo bloat` does not attribute):

| | .text |
|---|---|
| `verve_electron`'s P10 modules (`api::app` 54.5 KiB with the single-instance lock inlined into `request_single_instance_lock`, `launcher` 4.2, `command_line` 3.0, `process` 2.2) | ~66 KiB |
| `verve_asar` (new in the binary: the overlay P10 installs in every isolate) | 26 KiB |
| `serde_json` (59.5 KiB) and `sha2`/`digest` (37 KiB): already linked through `boa_engine` and `scrypt`; P10 adds the `package.json` and single-instance message parsing, and `verve_asar`'s header and integrity code | shared, part of the delta |
| `windows` / `windows_registry` / `windows-sys` thunks for Known Folders, the registry, the mutex and pipe, memory figures | small, not attributed |

Nothing in the list is a dependency that is not already in the Electron build: the new crate edges are `verve-asar` (a workspace
crate), `serde_json`, `sha2` and `windows-sys` (all in the graph before). The glue is already `opt-level = "s"` with fat LTO, so there
was no cheaper profile to move it to. Left in on purpose: the asar overlay (task section 2) and the registry code (protocol clients,
login items) are the two largest pieces that are P10's own.

## P34: the shell's window management

`electron/p34-gpui-shell`: `cargo build --release -p verve-gpui --bin electron --features jit` is 33,385,472 bytes at the branch's last
code commit (`270aca59`); 0.61 MB is left under the 34 MB cap. The base `docs/electron-plan` `82079241` was not built here: against P10's
33,144,832 the figure is +240,640 bytes, which includes whatever merged between P10 and the base (P84's call frame work among it), so
the base measurement is the one to subtract.

Where P34's own code is (`cargo bloat --release --crates`, `.text`): `verve_gpui` 54.3 KiB in all (`window.rs`, `report.rs`,
`app_region.rs`, `shell.rs`, `platform/windows.rs` and `taskbar.rs`; the pre-P34 shell was a few KiB of it), `gpui_windows` and `gpui`
are GPUI's own and unchanged. The rest of the growth is the `windows-sys` thunks (`user32`, `shcore`, `ole32` imports and their
`.rdata`/`.pdata`/relocation entries, about 60 imports) and the generic GPUI code that the `DomView` canvas and `observe_*`
closures instantiate, which `cargo bloat` does not attribute to the crate that asked for it.

Nothing is a new crate: `raw-window-handle` and `windows-sys` were in the graph (`raw-window-handle` through GPUI), and `objc2` is
macOS-only. The biggest single pieces, by reasoning from the code: `Window::apply` (a match arm per `WindowOp`, about 25 calls into
`platform::windows`), `open` with `gpui_options`, the subclassed window procedure, `displays()` and the hand-written `ITaskbarList3`
vtable. The drag-area subtraction and `diff` are a few hundred bytes each.

## P12: IPC

`electron/p12-ipc`: `cargo build --release -p verve-gpui --bin electron --features jit` is 33,557,504 bytes against 33,302,016 for
`docs/electron-plan` `82079241` built the same way, +255,488 bytes (+0.77 %); 0.44 MB is left under the 34 MB cap. No dependency was
added to the build (`boa_gc` was already linked through `verve`; `verve-electron` only names it for `#[derive(Trace)]`).

Where the package's own code is (`cargo bloat --release --filter verve_electron`, `.text`; `verve_electron` is 226.7 KiB in all, P10's
~66 KiB of it):

| | .text |
|---|---|
| `MainGuest::from_renderer` (the dispatch of `Ipc`/`Invoke`/`SendSync`/`Post`, with `ipc_main::receive` and the event builders inlined into it) | 16.4 KiB |
| `RendererGuest::new` (now also installs `ipcRenderer`; the `IpcRenderer` class and its method table are inlined, the rest was there) | share of 16.6 KiB |
| `ipc_main` (`IpcMainImpl` class and handle table, `sendSync` reply, `invoke` answers) | ~20 KiB |
| `ipc_renderer` (`send`, `invoke`, `sendSync`, `postMessage`, hearing) | ~14 KiB |
| `message_port_main` (`MessageChannelMain`, `MessagePortMain`, the beat that hears them) | ~12 KiB |
| `contents_ipc`, `web_frame_main` | ~7 KiB |
| `verve::messaging` remote ports and `verve::clone`'s error and "alive" checks | ~12 KiB |

The rest of the growth is `.rdata`, `.pdata` and relocations, which `cargo bloat` does not attribute. The per-module figures are
sums of the symbols `cargo bloat` lists, rounded; the dispatch in `MainGuest::from_renderer` is the biggest single piece and was not
shrunk.

## P20: the page loader

`electron/p20-page-loading`: `cargo build --release -p verve-gpui --bin electron --features jit` is 33,731,072 bytes against
33,302,016 for `docs/electron-plan` `82079241` built the same way, +429,056 bytes (+1.29 %); the first measurement, before the
review's fixes, was 33,638,912 (+336,896), and after the first batch 33,566,720 (+264,704). The second batch added the write
insertion point, the attribute-driven handler/script preparation, the stylesheet ordering and blocking rules, the token-reading
module scanner and the import map's spec checks (+164,352). The fixes took the module-graph bookkeeping into one table (`Load::mods`) and out of
three parallel maps, and the `file:`/navigation checks replaced a longer ad-hoc one.

Where it is (`cargo bloat --release --crates --filter verve_dom`; `.text`): `Document::pump_loads` with the load state machine
inlined 42.7 KiB, `html::Parser::scan` and its tag/element functions (`scan` was split into several functions; the 13.9 KiB figure was for the earlier single one), `load::script::connected` 8.5 KiB; the
rest is `ElectronLoader` and the `RendererGuest`/`Hub` navigation code (small), the kernel's `ImportMap` and web resolution
(`src/esm.rs`, `src/import_map.rs`, a few KiB) and `.rdata`/`.pdata`/relocations that `cargo bloat` does not attribute. No new
crate edge: `url`, `serde_json` and `boa_gc` were in the graph. Left in: the module-graph scanner (`load/modules.rs`) and the
`@import` handling are the two pieces that are P20's own and have no cheaper form; nothing else was cheap to cut.

Third review's fixes (rebased on `docs/electron-plan` `4ffdcaa6`, base 33,653,760 bytes): the tip before them built to 34,089,472 (+435,712); `with_dom<R>`'s tail (the
`joined` collect, `connected`, `page_changes`, the `written` loop, the observers' and custom elements' hooks) was copied into each of its ~137 callers, and moving it into one non-generic
`#[inline(never)] settle` together with the other fixes (the best-effort dynamic-import prefetch, the generation checks, `order_sheets` as an in-place insertion sort instead of a
`sort_by` instantiation) brought it to 33,833,472, -256,000 bytes against the tip before and +179,712 (+0.53 %) against the base. (`cargo bloat --filter verve_dom` did not name the
functions under that filter, so the split is not itemised.)

Fourth review's fixes (the `file:` rule decided by the document, `Isolate::retire` split into its own kernel commit, the captured `Response.prototype.url` getter): 33,838,592 bytes, +184,832 (+0.55 %) against the base and +5,120 against the third round.



## P14: system integration A

`electron/p14-system-a`: `cargo build --release -p verve-gpui --bin electron --features jit` is 34,126,336 bytes against 33,839,104 for
`docs/electron-plan` `125d2d8c` (the figure the coordinator gave; the base was not rebuilt), +287,232 bytes (+0.85 %); the task allowed 1.2 MB and
the aim was 600 KB or less. The cap (35,651,584) leaves 1.53 MB.

No new crate edge: `image` is now declared once in `[workspace.dependencies]` with the feature list `verve-dom` already used (`bmp, gif, ico,
jpeg, png, webp`), so `nativeImage` adds no codec; `getrandom` was in the graph through `verve`. `rfd`, `arboard` and the `windows` crate were
not added: the clipboard, DPAPI, `ShellExecuteW`, the recycle bin, the idle time and power queries are `windows-sys` calls (feature flags
only), and the shell's dialogs are GPUI's own prompts. The per-piece split was not measured (`cargo bloat` was stopped by the coordinator
to spare the shared machine); the whole figure is the only measurement, to be itemised by the main session if wanted.

## P21: preload, contextBridge and isolated worlds; the P13/P14/P21 batch

`docs/electron-plan` `60e86fd7`, with P13's first half, P14 and P21 merged: `cargo build --release -p verve-gpui --bin electron --features jit`
is 34,431,488 bytes against 33,839,104 for `125d2d8c` before the batch, +592,384 bytes (+1.75 %). The cap (35,651,584) leaves 1.22 MB.

P13's first half measured +110,592 and P14 +287,232 on their own branches, which leaves about 194,560 bytes (+0.57 %) for P21. P21 was not
built on its own, to spare the shared machine. It adds no crate and changes no manifest: the worlds, the bridge's copy, the per-world classes
and the mirrored events are kernel and `verve-dom` code.

## P13: the second half (`webContents`)

`electron/p13-webcontents` at its tested tip (the tree `docs/electron-plan` has after the merge): `cargo build --release -p
verve-gpui --bin electron --features jit` is 34,679,808 bytes against 34,431,488 for `8e259992` (the batch above), +248,320 bytes (+0.72 %);
the brief aimed at about 250 KB. The cap (35,651,584) leaves 0.97 MB. No crate or manifest changed: the class, the history, the event
table, `window.open`'s side of the main process, the input hooks and the heartbeat are all `verve-electron` code over what was there.

## R1: the refactor gate

Two branches, measured each at its tested tip with `cargo build --release -p verve-gpui --bin electron --features jit`:

- `electron/refactor-api` (refactor A, `verve-electron`: `msg/` and `hub/` split by domain, one way to settle, report, check and
  send): 34,676,224 bytes against 34,679,808 for `35ab2dd0` (P13's second half), −3,584 bytes.
- `electron/refactor-r1-toolkit` (refactor B, the kernel and `verve-dom`: the 53 toolkit copies and `verve-dom`'s legacy helpers
  replaced by `verve::native` and `verve::encoding`): 34,617,856 bytes against 34,676,224 for `3923d2e0` (refactor A merged; B merged as `7936804e`),
  −58,368 bytes.

Together −61,952 bytes (−0.18 %). The cap (35,651,584) leaves 1.03 MB. Neither branch adds a crate or changes a manifest;
the bytes come from builders and helpers that each existed several times over and now exist once.

## P15: Menu, MenuItem, Tray and globalShortcut

`electron/p15-menu-tray` at b3b39ebf (merged as `88d46a4e` after seven small fixes that move no measurable size): `cargo build --release -p verve-gpui --bin electron --features jit` is
35,122,688 bytes against 34,617,856 for `b1a27600`, +504,832 bytes (+1.46 %). The package's budget was 300 KB, then the task's own
400 KB once the user raised the cap to 36 MB (37,748,736) on 2026-11-07. The coordinator accepted the overrun: each of the last two fix
rounds took only 8–9 KB off, and the cap leaves 2.6 MB after P15.

Where it goes (`cargo bloat --release --crates` and per function, unstripped, first round):
- **The three new crates are small.** muda is 35 KiB, and tray-icon and global-hotkey are a few KiB each. `windows-sys 0.59`, a second
  copy that every published global-hotkey requires, has no code of its own.
- **The rest is P15's own code in `verve_electron` and `verve_gpui`**, about 4,800 lines. Named functions come to about 140 KiB. The
  largest are:
  - `menu_state::read_nested`, 11.9 KiB;
  - `MenuItem::init`, 8.1 KiB;
  - `menu::sort::sort_entries`, 8.0 KiB;
  - `click_item`, `popup`, `build_from_template` and `Shortcuts::apply`, 5–7 KiB each.
  The remainder is per-type generic copies, closure glue, the role tables and the unwind tables.
- **Already cut:**
  - one `Keyed<V>` map instead of a `BTreeMap<u32, T>` per kind;
  - static role labels;
  - no `Debug` formatting on release paths;
  - merged helpers.

Candidates for P42: split `read_nested` and `MenuItem::init` so they stop inlining their helpers, and drop the headless shell's menu
model from builds that never run `--headless`.

The GPUI fork's `image` features compile nine decoders Verve never uses. exr and tiff alone are 174 KiB of `.text`, and the user's fork
patch (2026-11-07) removes them. That is not counted here, because it is in the base too.

## P30: box layout and drawing (verve-layout)

`electron/p30-boxes` at its tested tip (72a4a473; merged as `e0ec4398` after P15): `cargo build --release -p verve-gpui --bin
electron --features jit` is 35,085,312 bytes against 34,617,856 for `b1a27600`, +467,456 bytes (+1.35 %). The budget was 250 KB,
re-set to 450 KB once the cost below was known, and the 17 KB over it was accepted. `docs/electron-plan` with P15 and P30 merged is
35,588,096 bytes; the cap (37,748,736) leaves 2.16 MB.

Where it goes (`cargo bloat --release --crates`, unstripped, before the rework):
- **taffy grows from about 196 KiB to 372 KiB.** verve-layout's `TaffyTree<()>` compiles block, flex, grid and float a second time
  beside GPUI's `TaffyTree<NodeContext>`. That can't be shared without verve-layout depending on GPUI, which the architecture forbids.
- **verve-layout itself is 88.7 KiB**: the CSS readers, the tree, placement and painting.
- **verve-gpui grew by about 35 KiB**: the element, plan, rasters, wheel and screenshot.
- **png's encoder came in through tiny-skia's `png-format`.** The rework encodes with `image`'s `PngEncoder` instead, and reuses
  verve-dom's blur, which took about 22 KB off.

## P43: logs, uncaught errors and the DevTools text dump (phase 1)

`electron/p43-devtools` rebased on P30 (784fb499; merged after two small fixes to the dump and its test): `cargo build --release
-p verve-gpui --bin electron --features jit` is 35,659,264 bytes against 35,588,096 for `df018328` (P15 and P30 merged), +71,168
bytes, within the 100 KB budget. The filter table, the colours and the parent-console attach are hand-written, with no `tracing`
or `env_logger`.

## P31: inline layout and text through GPUI's text system

`electron/p31-inline-text` at its tested tip (713e900b; merged as `7d8fb819` after P43): `cargo build --release -p verve-gpui --bin
electron --features jit` is 36,048,384 bytes against 35,588,096 for `df018328` (P15 and P30 merged), +460,288 bytes (+1.29 %). The
budget was 300 KB, re-set to 350 KB after the first measure (+445,440). The 110 KB over it was accepted so that P16 and P31 could
merge, and the cut is left to P42. `docs/electron-plan` with P15, P30, P43 and P31 merged is 36,118,016 bytes, +458,752 on P43's
35,659,264; the cap (37,748,736) leaves 1,630,720 bytes.

The cost is P31's own code:
- the inline formatting context: lines, breaks, atomic inlines, and whole-block RTL;
- the text measurer on GPUI's shared text system, with its shape and resolve caches;
- `@font-face` loading and reading a face's names;
- the text items, selection and caret of the display list.

Candidates for P42: the monomorphised paint and measurer paths, and the font-table parsing.

## P16: protocol, sessions, net, cookies, webRequest, permissions, proxies and downloads

`electron/p16-protocol-session` at its tested tip (7bb3b89b; merged as `c00a983a` after P31): `cargo build --release -p verve-gpui
--bin electron --features jit` is 35,335,168 bytes against 34,617,856 for `b1a27600`, +717,312 bytes (+2.07 %). The budget was 200
KB, re-set to 500 KB after the first measure (+713,728). The round meant to cut it split `MainGuest::from_renderer` and moved the
proxy to a per-request route, but it took nothing off. The 217 KB over the budget was accepted so that P16 could merge, and the cut is
left to P42. `docs/electron-plan` with P16 merged is 36,822,016 bytes, +704,000 on P31's 36,118,016; the cap (37,748,736) leaves
926,720 bytes.

Where it goes (`cargo bloat --release`, unstripped, before that round): P16's named functions come to about 340 KiB.
- **verve-electron's API modules**: about 205 KiB for protocol, net, session, cookies, webRequest, permissions and downloads.
- **The kernel**: about 70 KiB for the `browser_net` hook and the changes to `network::fetch`.
- **The Hub**: about 38 KiB for sessions, cookies and proxies.
- **verve-dom**: about 22 KiB for cookies, permissions and downloads.
- **The rest** is generic copies, closures and data.

The largest functions were `MainGuest::from_renderer` (50.5 KiB, one match, since split by message family), `net_request::init_request`
(13.0 KiB), `web_request::run` (11.3 KiB), `net_request::incoming_message` (8.7 KiB) and `protocol_serve::start` (8.0 KiB).

Candidates for P42: net_request's closure per method, and the near-copies between the request and download paths.

## P43: the inspector window and the REPL (phase 2)

`electron/p43-inspector` at its tested tip (744b2afe; merged as `3c6b8eb8` on `124ca9af`): `cargo build --release -p verve-gpui
--bin electron --features jit` is 37,128,192 bytes against 36,822,016 for `124ca9af` (P16 merged and the cap raised), +306,176 bytes
(299 KiB), within the 300 KiB budget. The cap (41,943,040) leaves 4,814,848 bytes.

The cost is P43's own code, with no new dependency:
- the inspector model in verve-gpui: the element tree updated from `Update`'s changes, computed styles, the box model and the console;
- the window: the tree, the styles and box-model panes, the console and the REPL line editor;
- the highlight and the element picker over the page window;
- the Hub's routing of REPL calls and replies, and the per-page console ring;
- in the kernel, `inspect_value` and Node's `UnhandledPromiseRejectionWarning`/`PromiseRejectionHandledWarning` text, with V8's
  naming of a reason.

## P24: live ranges and selection, contenteditable editing, input-method composition (phase 1)

`electron/p24-editing` merged on `docs/electron-plan` after P43 phase 2: `cargo build --release -p verve-gpui --bin electron
--features jit` is 37,295,616 bytes against 37,128,192 for P43 phase 2's merge, +167,424 bytes. It was measured at 6feb23de; the
tested tip 539d4d10 adds only the doctype case of `deleteContents`. Alone on `124ca9af` it measured
+155,648. The budget is 450 KB for both phases. The cap (41,943,040) leaves 4,647,424 bytes.

The cost is verve-dom's own code, with no new dependency (`unicode-segmentation` was already in the graph):
- live ranges in the arena and their boundary rules, and `Range`/`StaticRange`/`Selection` on them;
- the contenteditable key paths, `beforeinput` with target ranges, the undo history and `execCommand`;
- composition in fields and editable regions, and the caret box for the candidate window.

## P35: pictures, background images and the media stubs (phase 1)

`electron/p35-images` merged on `docs/electron-plan` after P43 phase 2 and P24 phase 1: `cargo build --release -p verve-gpui --bin
electron --features jit` is 37,452,288 bytes against 37,295,616 for P24's merge, +156,672 bytes. It was measured at 31dfdba6; the
tested tip 3a2ff089 adds only a guard in the cascade's `revert-layer` and test waits. Alone on `124ca9af` round 1 measured +133,120.
The budget is 400 KB for both phases. The cap (41,943,040) leaves 4,490,752 bytes.

The cost is P35's own code, with no new crate (it decodes with P25's `canvas::decode`, through `image`, which was already linked):
- source choice (`srcset`, `sizes`, `<picture>`) and the `background` shorthand opened into per-layer longhands, in verve-dom;
- intrinsic sizes, `object-fit`/`object-position` and background tiles, in verve-layout;
- one decode thread per page and the published image table, in verve-electron;
- the picture cache and drawing in both painters, in verve-gpui.

## P24: clipboard events, drag and drop, and mouse selection (phase 2)

`electron/p24-editing` merged on `docs/electron-plan` after P35 phase 1: `cargo build --release -p verve-gpui --bin electron
--features jit` is 37,627,904 bytes against 37,452,288 for P35's merge, +175,616 bytes, measured at the merge c2a87aa0. With phase 1
(+167,424) P24 has cost 343,040 bytes of its 450 KB budget for both phases. The cap (41,943,040) leaves 4,315,136 bytes.

The cost is P24's own code, with no new dependency:
- `DataTransfer`, the `copy`/`cut`/`paste` events with their default actions, transient activation and `navigator.clipboard`, in
  verve-dom;
- drag and drop inside the page and from the system, and selection by dragging the pointer, in verve-dom;
- the clipboard messages and dropped files, in verve-electron, and the shells' clipboards (in memory when the shell may not touch
  the desktop);
- HTML serialization that writes end tags for empty foreign elements, with XML serialization kept apart.

## P32: the input bridge (phase 1)

`electron/p32-input` merged on `docs/electron-plan` after P24 phase 2 (merge 67ecbefe, then the integration with P24 and two review
rounds on top): `cargo build --release -p verve-gpui --bin electron --features jit` is 37,714,432 bytes against 37,627,904 for
P24's size note, +86,528 bytes, measured at 8650a0fa. Alone on `2cd509f2` round 1 measured +74,240. The budget is 200 KB for phase 1
and 400 KB for both phases. The cap (41,943,040) leaves 4,228,608 bytes.

The cost is P32's own code. `url` became a direct dependency of verve-gpui, but it was already linked through verve-dom and
verve-electron:
- the keymap from GPUI keystrokes to the page's `key`/`code`, the key route (`before-input-event`, the page, then the menu for an
  unhandled key), the typed-character queue and dead keys, in verve-gpui;
- the pointer, wheel and cursor bridge, the hit test against the display list's hitboxes, drag areas, and the input-method bridge,
  in verve-gpui;
- pointer fields, the focus ring's input origin, ending a composition on a focus change, and what a key's default action did, in
  verve-dom;
- the page events for the cursor, the link under the pointer and the zoom wheel, and the menu lookup shared by both shells, in
  verve-electron.

## P35: inline SVG, canvas surfaces and animated pictures (phase 2)

`electron/p35-images` merged on `docs/electron-plan` after P32 phase 1: `cargo build --release -p verve-gpui --bin electron --features
jit` is 38,151,168 bytes against 37,714,432 for P32's size note, +436,736 bytes, measured at the branch's tip before the last change
(a test only). With phase 1 (+156,672) P35 has cost 593,408 bytes against its 400 KB budget for both phases, over by about 190 KB.
The cap (41,943,040) leaves 3,791,872 bytes.

Where it goes (cargo-bloat, `.text`, the branch's first round against its base; the later rounds added about 28 KB of P35's own
code):
- resvg's renderer, +110 KiB: GPUI links usvg, but this binary never reached resvg's drawing code before;
- resvg's own decoders for pictures inside an SVG (its `raster-images` feature: zune-jpeg, png, image-webp), +144 KiB. The feature
  is on because the GPUI fork's workspace `Cargo.toml` enables it, and features unify across the build. Turning it off there would
  give these back, at the cost of SVGs not drawing pictures embedded in them;
- P35's own code (the SVG writer, frames, surfaces, budgets) in verve-layout, verve-gpui, verve-electron and verve-dom, about 70 KiB;
- the rest is in `std` and rounding.

## P32: form controls (phase 2, part 1)

`electron/p32-controls` merged on `docs/electron-plan` after P35 phase 2: `cargo build --release -p verve-gpui --bin electron --features
jit` is 38,218,240 bytes against 38,151,168 for P35's size note, +67,072 bytes, measured at the merged tip. P32 has now cost 153,600
bytes of its 400 KB for both phases; part 2 (the `<select>` popup, range drag, the pickers, file drops, the echo) is still to come.
The cap (41,943,040) leaves 3,724,800 bytes.

The cost is P32's own code, with no new crate: control sizes and baselines and the field's caret, selection and composition rects in
verve-layout, the UA sheet's control rules and the per-field undo history in verve-dom, the drawing of controls and the caret in
verve-gpui, and `Choose` in verve-electron.

## P32: form controls (phase 2, part 2a)

`electron/p32-controls` (part 2a) merged on `docs/electron-plan` after part 1: `cargo build --release -p verve-gpui --bin electron
--features jit` is 38,299,648 bytes against 38,218,240 for part 1's size note, +81,408 bytes, measured at the branch tip (the merged
tree is the same). P32 has now cost 235,008 bytes of its 400 KB, which leaves 174,592 bytes for part 2b (the pickers, the echo, list
box clicks and the leftovers). The cap (41,943,040) leaves 3,643,392 bytes.

The cost is P32's own code, with no new crate: caret placement, word and line selection, drags and the caret reveal in verve-dom and
verve-layout, the drop-down's pop-up (`popup.rs`) and the system file drop (`drop.rs`) in verve-gpui, list box rows in verve-layout,
and range drags in verve-dom.

## P32: form controls (phase 2, part 2b, first half)

`electron/p32-controls` (part 2b's first half: file inputs, the typing echo, list boxes, the input method's character index, the pop-up
hole in the drag area, horizontal caret reveal) merged on `docs/electron-plan`: `cargo build --release -p verve-gpui --bin electron
--features jit` is 38,379,520 bytes at the branch tip against 38,299,648 for part 2a's size note, +79,872 bytes (the merged tree adds only
the licence files). P32 has now cost 314,880 bytes of its 400 KB, which leaves 94,720 bytes for the second half of part 2b (the colour and
date pop-ups, part 1's and phase 1's leftovers, GPUI test-support, the forms fixture's pixel comparison). The cap (41,943,040) leaves
3,563,520 bytes.

The cost is P32's own code, with no new crate: the file input's dialog round trip and `FileList` in verve-dom and verve-electron, the
echo (`echo.rs`) and the shared "takes text" check in verve-gpui, the list box (`list_box.rs`) in verve-dom and its rows in verve-layout.

## P36: element geometry

`electron/p36-element-geometry` merged on `docs/electron-plan` after P32 part 2b's first half (the two met only in import lists).
On its own base de1c04e67, `cargo build --release -p verve-gpui --bin electron --features jit` is 38,324,736 bytes against 38,299,648,
+25,088 bytes of its 30 KB budget, with no new crate: the per-node geometry provider (`LayoutEngine::client_box`/`offset_box`,
`Document::set_geometry_provider`) in verve-layout and verve-dom, table cells grown to their column and row, and scroll extents counted
as Chromium counts them. The merged tree's size is measured by the merged-tree check.

The merged tree after P32 part 2b's first half and P36 (f36d812b4) is 38,404,608 + 1,024 = 38,405,632 bytes measured, against the
38,379,520 + 25,088 = 38,404,608 the two notes add up to (1 KB of rounding in the link). The cap (41,943,040) leaves 3,537,408 bytes.

## P41: Obsidian, the first real app

`electron/p41-obsidian` (the fixes Obsidian 1.9.14 needed, all general) merged on `docs/electron-plan` after P36: on its base
f36d812b4, `cargo build --release -p verve-gpui --bin electron --features jit` is 38,490,112 bytes against the merged plan's 38,405,632,
+84,480 bytes, with no new crate: the linked bindings, the worker host and its origin rules in the kernel and verve-dom, the cascade and
computed-style cache, `removeAttributeNode`, the frame clock. The cap (41,943,040) leaves about 3,452,928 bytes.

## P32: form controls (phase 2, part 2c, the end of the package)

`electron/p32-controls` (part 2c: the colour, date and time pop-ups, the leftovers of parts 1 and 2b and of phase 1, GPUI test-support as a
dev-dependency only, the forms picture check) merged on `docs/electron-plan` after P41: on its base 9a45ecdf1, `cargo build --release -p
verve-gpui --bin electron --features jit` is 38,455,808 bytes against the merged plan's 38,405,632, +50,176 bytes, with no new crate in the
release build (`cargo tree -e normal` gains nothing; Cargo.lock gains dev-only packages). P32 cost 365,056 bytes of its 400 KB in all.
The merged tree's size is measured by the next merged-tree check.

## P40: the npm package and release layout

`electron/p40-npm-dist` merged on `docs/electron-plan` after P32: on its base de1c04e67, `cargo build --release -p verve-gpui --bin
electron --features jit` is 38,365,184 bytes against 38,299,648, +65,536 bytes for the Windows resources (VERSIONINFO, icon), the fuse
section, the integrity checks and the launcher's `.asar` handling; the npm package and scripts add nothing to the binary. The merged tree's
size is measured by the next merged-tree check.

The merged tree after P41, P32 part 2c and P40 (c0e4619e8) is 38,606,848 bytes measured by the merged-tree check, against 38,405,632
after P36: +201,216 for the three, as their notes add up to within link rounding. The cap (41,943,040) leaves 3,336,192 bytes.

## P26: worker confinement (security)

`electron/p26-worker-confinement` merged on `docs/electron-plan` after P40: on its base 83035ce3f, the release `electron.exe` is
38,491,136 bytes against 38,490,112, +1,024 bytes. The merged tree's size is measured by the next merged-tree check.
The merged tree after P26 (55454031c) is 38,608,896 bytes measured by the merged-tree check (+2,048 over 38,606,848). The cap leaves
3,334,144 bytes.

## P33: incremental rendering (phase 1)

`electron/p33-incremental` (phase 1) merged on `docs/electron-plan` after P26: on its base ec710bf8a, the release `electron.exe` is
38,671,872 bytes against 38,606,848, +65,024 bytes of P33's 150 KB, with no new crate (the trace writer, the impact table, the narrowed
restyle, chunks and culling). The merged tree's size is measured by the next merged-tree check. Benchmarks (release, p50), base → phase 1:
shell plan of the first list 1.18 ms (10,003 commands) → 0.16 ms (128); scroll, shell 1.05 → 0.37 ms, renderer 7.9 → 8.5 ms; text edit
270 → 271 ms (still a full layout: phase 2); idle 16 ms of CPU in 10 s (met).
The merged tree after P33 phase 1 (d35fa4c80) is 38,673,920 bytes measured by the merged-tree check (+65,024 over 38,608,896, as the note
says). The cap leaves 3,269,120 bytes. Obsidian 1.9.14 on the merged release build opens its vault and shows `Welcome.md` within 12 s, drawn
as before.

## P33: incremental rendering (phase 2)

`electron/p33-phase2` merged on `docs/electron-plan` (aab32f2db) after P33 phase 1: on its base d35fa4c80 (38,673,920 bytes) the release
`electron.exe` is 38,739,456 bytes, +65,536 bytes, so P33 has used 130,560 of its 150 KB, with no new crate (the re-read of one block, the
shaping cache, the scroll table, the host frame clock and its high-resolution timer for undrawn windows; `windows-sys` gains two features).
Benchmarks (release, p50; isolated runs): scroll in the layout engine 0.39 ms (both sides p95 1.4 ms), a wheel through the renderer with
`publish` 2.7 ms (a `scrollTop` reader the same, a `getBoundingClientRect` reader 5.1 ms), a text edit 19 ms (from 271 ms; under one frame
is the next round), idle 0 ms of CPU in 10 s. Frames match Electron 39.8.10 on a real window: 60 Hz shown (focused or not); hidden, no
frames and script timers at 1 s; `show: false`, 60 Hz until the first paint and then 1 Hz; `backgroundThrottling: false`, 60 Hz.

## P33: incremental rendering (phase 3)

`electron/p33-phase3` merged on `docs/electron-plan` (d65f1d654) on its base 95f7d4ed2 (38,739,456 bytes): the release `electron.exe` is
38,761,984 bytes, +22,528 bytes, so P33 has used 153,088 bytes over its three phases, inside its 150 KiB (153,600), with no new crate.
Benchmarks (release, p50): a scroll in the layout engine 0.001 ms (each step asserted to move, the last compared with a fresh layout), a wheel
through the renderer 0.13 ms (a `scrollTop` reader 0.13, an editor's caret 0.15, a `getBoundingClientRect` reader 1.47), a text edit 16.9 ms
(p95 20.1), a text edit on a page of 500 lines with three atomic inlines each 353 ms (the next round), idle 0 ms of CPU in 10 s.
On a real window (posted `WM_MOUSEWHEEL`), ten notches over the 2000-row list end at the `scrollTop` Electron 39.8.10 ends at; Verve moves
each notch at once where Chromium eases it in over ~100 ms, and a `:hover` rule that changes under the pointer while the list scrolls costs
~300 ms a notch (a restyle and layout of the whole page): both are the next round's.

## P33: incremental rendering (phase 4, first half)

`electron/p33-phase4` (steps 1 and 2) merged on `docs/electron-plan` on its base 2a909c814 (38,761,984 bytes): the release `electron.exe` is
38,780,416 bytes, +18,432 bytes of phase 4's own 40 KiB, with no new crate. A hover on the 2000-row list went from about 300 ms (the
`background` shorthand's longhands were classed as layout, so every hover was a rebuild and a layout of the whole page) to 2.6 ms p50 in the
engine and 3.2 ms through the renderer (the first hover after a scroll still places the page: ~105 ms); on a real window, ten wheel notches
with the pointer over hovered rows end at 1.20 s against 2.96 s before (1.15 s with no hover rule; Electron 39.8.10 eases them in and ends at
1.38 s). A text edit beside 1500 atomic inlines went from 353 ms to 24 ms; a plain text edit is 17.7 ms (p95 20.7); idle 0 ms in 10 s.

## P33: incremental rendering (phase 4, second half)

`electron/p33-phase4b` merged on `docs/electron-plan` on its base be9573782 (38,780,416 bytes): the release `electron.exe` is 38,823,424
bytes, +43,008 bytes, so phase 4 is +61,440 bytes against its 40 KiB (40,960): **20,480 bytes over, accepted by the coordinator**. The two
large pieces are each a measured win that no smaller change gave: the in-place text edit (`edit.rs`, the text chunk repaint and the patched
tables: a text edit on list2000 went from 17.7 to 7.7–9.8 ms p50, from 271 ms before P33) and Chromium's smooth wheel (`Smooth`/`Glides`,
shared by the shell and the renderer: on a real window ten notches give 26, 82, 134, 173, 224 … and end at 1.34 s against Electron
39.8.10's 1, 31, 74, 117, 172 … and 1.38 s). Three review rounds took the duplicated glide tables out; the rest is features. The cap
(41,943,040) leaves 3,119,616 bytes. Other benchmarks (release, p50): a hover 3.1 ms and the first hover after a scroll 2.6 ms (each
maximum is the cold first iteration, ~105 ms), a frame of a glide 0.55 ms (3.0 ms when the page's `scroll` handler reads a rect), a text
edit beside 1500 atomic inlines 16.2 ms, idle 16 ms of CPU in 10 s. Not done: floats on the warm path and wheel latching (「状态」).

## R2: the refactor gate

Two branches, each measured at its tested tip against `bcc547474` (38,823,424 bytes), with `cargo build --release -p verve-gpui --bin
electron --features jit`:

- `electron/refactor-r2-electron` (`verve-electron`: the shell dispatch in one exhaustive match, the sandbox rule and world creation in one
  place each, long functions split one step each): 38,814,720 bytes, −8,704. Merged as `357fd02c6`.
- `electron/refactor-r2-dom` (`verve-dom`: the four oversized files split by responsibility, the workspace lints, the installs and the
  pseudo-class tests one function per family): 38,825,472 bytes, +2,048. Merged as `c461ea8d6`.

Neither branch adds a crate or a dependency. The merged tree is measured by the plan check after both merges. The cap (41,943,040) leaves
about 3.1 MB.

## R3: the refactor gate

Two branches, each measured at its tested tip against `57943d57c` (38,818,816 bytes), with `cargo build --release -p verve-gpui --bin
electron --features jit`:

- `electron/refactor-r3-paint-input` (the display list's boundary with the plan written down, one key table in `verve_dom::keys` for
  the GPUI keymap, accelerators and `sendInputEvent`, verve-gpui's first pass): 38,815,744 bytes, −3,072. Merged as `4fe384059`.
- `electron/refactor-r3-style-2` (one reader per kind of CSS value in `verve_dom::css`, R2's carried items, and five fixes that
  merging the copies brought out): 38,827,008 bytes, +8,192. The most is `css/transform.rs` and the font-family reader, which keeps
  the old readings of invalid lists. Merged as `f61697529`.

Neither branch adds a crate or a dependency. The merged tree is measured by the plan check after both merges.

## P42: performance and startup (phase 1)

`electron/p42-perf` merged on `docs/electron-plan` at its base 24308f427 (38,823,936 bytes, the R3 plan check's build): the release
`electron.exe` is 38,829,056 bytes, +5,120 bytes for the startup trace (`VERVE_TRACE_STARTUP`); the harness is scripts and documents
only. No new crate. The cap (41,943,040) leaves 3,113,984 bytes.

## P27: realm grants

`electron/p27-realm-grants` merged on `docs/electron-plan` (78436b76d, after P42's first phase) as `60be7bfc4`; the branch's base was
24308f427 (38,823,936 bytes) and its tested tip 38,842,880 bytes, +18,944 bytes for the per-world module rules and maps, the import base,
the main world's import map and the document's own handler scripts. No new crate. The merged tree is measured by the plan check after
P42's second phase merges.

## P42: performance and startup (phase 2a)

`electron/p42-phase2a` merged on `docs/electron-plan` (after P27) as the merge above this note; its base was 78436b76d (38,829,056 bytes)
and its tested tip 38,841,856 bytes, +12,800 bytes for the finer startup trace, the GPU warm-up thread, the held main script and the code
cache's wiring (`hub/code_cache.rs`). No new crate. The merged tree (P27 and this) is measured by the plan check that follows.

## P42: performance and startup (phase 2b)

`electron/p42-phase2b` merged on `docs/electron-plan` at its base e6788b3af (38,864,384 bytes): the release `electron.exe` is 38,949,376
bytes, +84,992 bytes. Most of it is the memory trace (`VERVE_TRACE_MEMORY`: the working-set walk, the thread census, the counters) and
the phase tags, which are compiled into every build; the counting allocator (`alloc-trace`) is a feature and is not. Putting the trace
behind a feature is a candidate for R4. No new crate. The cap (41,943,040) leaves 2,993,664 bytes.

## P37: list markers

`electron/p37-list-markers` merged on `docs/electron-plan` (after P38 and P39 were planned; its base f5a0d3e9d, 38,949,376 bytes) as
the merge above this note. Its tested tip makes the release `electron.exe` 38,993,408 bytes, +44,032 bytes against a budget of
40 KiB (40,960). The first three rounds landed at 40,960 exactly; the fourth added the closed `details` and paid for most of it with
two trims (the Latin alphabets made by a generator, the list of known numbering types dropped). The 3,072 bytes over are the
review's scope: the disclosure triangles, the `summary` rules, the closed `details`, counting gated on what it reads. No new crate.
The cap (41,943,040) leaves 2,949,632 bytes.

## P38: generated-content boxes

`electron/p38-generated-boxes` merged on `docs/electron-plan` at its base 33942c7a2 (38,993,408 bytes) as the merge above this note:
the release `electron.exe` of its tested tip is 39,008,256 bytes, +14,848 bytes (budget 40 KiB). Small for what it does, because a
generated box goes through the element paths (style, boxes, paint, hit test) under an id of its own instead of new ones. No new
crate. The cap (41,943,040) leaves 2,934,784 bytes.

## P39: logical properties

`electron/p39-logical-properties`, rebased on the plan with P38 merged (66438472b, 39,008,256 bytes), merged as the merge above this
note: the release `electron.exe` of its tested tree is 39,041,536 bytes, +33,280 bytes against a budget of 32 KiB (32,768). The
mapping and the user agent sheet took about 15 KiB; the rest is what the review and Electron's answers added to what scripts read
(lengths in px, `var()` opened in shorthands, the inline-style order). The 512 bytes over are those general fixes. No new crate. The
cap (41,943,040) leaves 2,901,504 bytes.

## Two fixes from looking at Obsidian's lists

The merge d79bd183b (image masks are not drawn until masks exist; `calc()` in a colour channel) on ee25e24e0 (39,041,536 bytes):
the release `electron.exe` of its tested tip is 39,036,416 bytes, -5,120 bytes, which is the code's layout moving rather than less
code. No new crate. The cap (41,943,040) leaves 2,906,624 bytes.

## P44: the GPUI fork's four changes

`electron/p44-gpui-fork` merged on `docs/electron-plan` (its base 64dc09413, 39,036,416 bytes): the release `electron.exe` of its
tested tip, with the fork pinned at 3672759c89, is 39,056,384 bytes, +19,968 bytes. Most of it is the frame-wanted machinery and the
devices thread with its shader warm-up in `gpui_windows`. No new crate. The cap (41,943,040) leaves 2,886,656 bytes.

## P45: CSS masks

`electron/p45-css-masks`, rebased on the plan with P44 merged (e99f6af28, 39,056,384 bytes), merged as the merge above this note:
the release `electron.exe` of its tested tree is 39,119,360 bytes, +62,976 bytes against a budget of 40 KiB (40,960). About 700
lines of new code; the cause of the size is not found yet: the release build keeps no symbols to read, and the one suspect looked at
(a `format!("{:?}")` cache key keeping `Debug` code) saved only about 7 KiB. A link map (`/MAP`) of a release build is the next step,
for R4. No new crate. The cap (41,943,040) leaves 2,823,680 bytes.

## P46 phase 1: the start-up trace for Obsidian

`electron/p46-obsidian-1s`, rebased on the plan with P44 and P45 (17e56bbaf, 39,119,360 bytes), merged as the merge above this note:
the release `electron.exe` of its tested tree is 39,180,288 bytes, +60,928 bytes against a budget of 8 KiB. The trace (script lines,
accounts, counters, `verve::timing`) is compiled into every build and off at run time, as P42's memory trace (+83 KB) is; both should
go behind a cargo feature that measurement builds turn on (R4). No new crate. The cap (41,943,040) leaves 2,762,752 bytes.

## P46 phase 2b and 2a: the classic-script cache, the cascade

- **2b, the classic-script code cache** (`electron/p46-script-cache`, merged first, 92c829e5e): tested on the plan at 5bbbdb09c
  (39,180,288 bytes), 39,183,360 bytes, +3,072.
- **2a, the cascade's cost per element** (`electron/p46-cascade`, 3a26a468d): tested alone on 5bbbdb09c, 39,202,816 bytes, +22,528:
  the ancestor Bloom filter, the shared-style cache, the per-compound sibling shapes and the per-phase timers (off at run time).
- **Merged tree** (3a26a468d): 39,205,376 bytes. The clippy fix that follows it (a4a011faa) splits functions and adds 512 bytes:
  39,205,888.

No new crate. The cap (41,943,040) leaves 2,737,152 bytes.

## P46 phase 2a round 6 and phase 3a: shared custom properties, the JS profiler

- **2a round 6, shared inherited custom properties** (`electron/p46-cascade2`, merged 1e0366973): tested alone on 93df767e3
  (39,205,888 bytes), 39,217,664 bytes, +11,776: `Style` becomes a struct with copy-on-write `Arc` inherited custom properties and a
  touched-keys list.
- **3a, the JS sampling profiler** (`electron/p46-js-profile`, merged 7f0bbc085): tested alone on 93df767e3, 39,265,280 bytes, +59,392:
  safe-point sampling in Boa (interpreter + JIT) and `VERVE_JS_PROFILE` folded/top writers in `verve`, `verve-electron` and `verve-gpui`
  (compiled in, off at run time; candidate for the R4 profiling feature alongside P42/P46 tracing).
- **Merged tree** (7f0bbc085): 39,277,056 bytes (+71,168 over 93df767e3).

No new crate. The cap (41,943,040) leaves 2,665,984 bytes.

## P46 phase 3b: background JIT compilation

`electron/p46-jit-bg` (merged as `4c608eafc` on `9d544d7c2`): the release `electron.exe` of its tested tree (`7d6a8e37e`) is 39,297,024 bytes, +19,968 bytes over `7f0bbc085` (39,277,056): the lazily spawned `boa-jit` worker thread, `CompileInput`/`CompiledBytes` snapshotting and `AtomicUsize` in-flight tracking in `boa_engine`, and `VERVE_JIT_BACKGROUND` in `verve`. No new crate. The cap (41,943,040) leaves 2,646,016 bytes.

## P46 phase 3c: style-only `offsetParent` and zero scroll offset fast path

`electron/p46-geom-fast` (merged as `a282bb85b` on `7cd7020a6`): the release `electron.exe` of its tested tree (`6b334a489`) is 39,310,336 bytes, +13,312 bytes over `4c608eafc` (39,297,024): `verve_dom::css::offset_parent`, `styles_along`, and the zero-offset fast path in `geometry::scroll_offset` (`scrollTop`/`scrollLeft`/`window.scrollX`/`window.scrollY`). No new crate. The cap (41,943,040) leaves 2,632,704 bytes.

## P46 phase 3d: classic-script code cache with global declarations

`electron/p46-script-globals-cache` (merged as `0a946b3c5` on `0dc292b95`): the release `electron.exe` of its tested tree (`e9d7ad260`) is 39,316,480 bytes, +6,144 bytes over `a282bb85b` (39,310,336): `Scope::append_withdrawn` and `BindingParts::semantic_flags` in `boa_ast`, code-cache format v4 serializing global lexical bindings with atomic validation/install in `boa_engine`. No new crate. The cap (41,943,040) leaves 2,626,560 bytes.

## P46 phase 3e: DirectWrite read-only system font lookup

`electron/p46-font-lookup` (merged as `49379e7c7` on `680ef6f9d`): the release `electron.exe` of its tested tree (`dbea7fbd9`) is 39,318,528 bytes, +2,048 bytes over `0a946b3c5` (39,316,480): `verve_gpui::dwrite_fonts` querying an isolated `IDWriteFontSet` with `checkForUpdates = FALSE` and caching the missing-family sentinel id in `GpuiMeasurer`. No new crate. The cap (41,943,040) leaves 2,624,512 bytes.

## P46 phase 3f: incremental cascade, transition fast path, and `offsetParent` cache prefix

`electron/p46-cascade-fast` (merged as `cad5281e5` on `f81c14a76`): the release `electron.exe` of its tested tree (`20ac7d13c`) is 39,330,304 bytes, +11,776 bytes over `49379e7c7` (39,318,528): shared `Pass` caches across refresh roots, pseudo-element style caching and `Arc::ptr_eq` short-circuit for non-generated pseudos, subject-filtered `:has()`/`:empty` reachability (`css/reach.rs`), clean cached ancestor prefix reuse in `cascade::styles_along`, cached custom-map hash rejection in `Style::eq`, and `AnimationStore` zero-allocation fast paths for nodes without active/configured transitions or animations. No new crate. The cap (41,943,040) leaves 2,612,736 bytes.

## P46 phase 3g: deferred display list / SVG drawings and non-generated pseudo filtering

`electron/p46-layout-lazy` (merged as `7f9f1e58d` on `573daee15`): the release `electron.exe` of its tested tree (`915898cfc`) is 39,340,032 bytes, +9,728 bytes over `cad5281e5` (39,330,304): `Style::plain` and on-demand `svg_provider` in `verve-dom`, plain-property `Impact::between` / non-generated pseudo filtering in `verve-layout/src/incremental.rs`, bounded `svg::Cache` retention across temporary hides, `LayoutEngine::update_geometry` / `ensure_display_list` / `svg_box` (splitting helpers/queries into `engine_helpers.rs` and `engine_query.rs`), and deferred geometry layout in `verve-electron/src/page_layout.rs`. No new crate. The cap (41,943,040) leaves 2,603,008 bytes.

## P46 phase 3h: compact inline rule buckets, zero-alloc matching, and skipping redundant full restyles

`electron/p46-style-match` (merged as `5ca48de0a` on `24a4aa56e`): the release `electron.exe` of its tested tree (`4bc9e06d0`) is 39,355,904 bytes, +15,872 bytes over `7f9f1e58d` (39,340,032): 12-byte inline `BucketEntry` with precomputed first-ancestor Bloom bit positions and flags, `:root`/`[attr]`/rarest-class bucketing, zero-allocation candidate iteration with borrowed `&Bloom` (`MatchCache` split into `MatchMemo` + `Ancestors`), single-backtrack-axis zero-alloc selector chain fast path, selector-level `:hover`/`:active` probing, `Cow`-borrowed attribute matching, `Arc<Rule>` sharing in `Sheet`, and skipping full restyles on empty `<style>` elements or `@media`-unchanged viewport/color-scheme updates when no viewport unit was resolved in the cascade. No new crate. The cap (41,943,040) leaves 2,587,136 bytes.

## P46 phase 3i: fast box-tree build, zero-alloc property reads, and `Arc<Style>` caches

`electron/p46-layout-build` (merged as `eb0b2c85e` on `32669bc6b`): the release `electron.exe` of its tested tree (`1db2d1cee`) is 39,368,192 bytes, +12,288 bytes over `5ca48de0a` (39,355,904): `Computed::style_arc` and `Snapshot::node_style` / `node_style_arc` in `verve-dom`; bounded `LayoutCache` (`crates/verve-layout/src/cache.rs`, 2,048 entries keyed by `Arc<Style>` + ABA-safe `Weak<Style>` across rebuilds, invalidated on `(viewport, root_font_size, fonts_gen)`) for cacheable `BoxProps` and `TextStyle`, early-exit `effective_display` before `BoxProps` construction on `display: none`/`inline`/`contents` and transparent elements, `Paint::read_span` for inline spans, static side/layer property tables replacing per-node `format!` allocations, skipping grid parsing outside grid containers and border width/color parsing on borderless sides, and visibility memoization + stack-based `holds_svg` in `incremental::classify`. No new crate. The cap (41,943,040) leaves 2,574,848 bytes.

## P46 phase 3j: deferred canvas system font scan and `boa_gc` tuning

`electron/p46-gc-canvas-fast` (merged as `740c74e47` on `313cd2851`): the release `electron.exe` of its tested tree (`3b43f29d0`) is 39,392,256 bytes, +24,064 bytes over `eb0b2c85e` (39,368,192): in `boa_gc`, raising the initial collection threshold from 1 MiB to 8 MiB with a 2x post-sweep growth factor, deduplicating already-marked objects in the iterative DFS `Tracer` (`boa/core/gc/src/trace.rs`), and shrinking oversized `pointers` storage when sparse; in `verve-dom`, deferring `fontdb::Database::load_system_fonts()` in `CanvasStore` until the first actual text draw/measure call (`fillText`/`strokeText`/`measureText`) instead of running during canvas creation. No new crate. The cap (41,943,040) leaves 2,550,784 bytes.

## P46 phase 3k: code-cache format v5, zero-copy authenticated load, and `sha2`/`hmac` opt-level 3

`electron/p46-code-cache-fast` (merged as `f16caa8f0` on `5ea27e3dc`): the release `electron.exe` of its tested tree (`6e03efe20`) is 39,424,512 bytes, +32,256 bytes over `740c74e47` (39,392,256): in `boa_engine`, upgrading code-cache format to v5 with a deduplicated string pool, delta+zigzag `source_map`, fixed-width `u32` offset tables for strings/scopes/codes, lazy UTF-8 `SourceText` (`spanned_source_text.rs`) with single-pass streaming `source_digest_utf8`, and zero-copy `Script::from_code_cache_authenticated` / `Module::from_code_cache_authenticated` that verify header, metadata, section bounds, and top-level `code[0]` up front while running full bytecode/table/binding verification on nested functions on first call; in `verve`, setting `opt-level = 3` for `sha2`, `hmac`, and `digest` in `Cargo.toml` (allowing LLVM to inline `sha2`'s x86 SHA-NI schedule helper) and switching `src/code_cache_load.rs` to the authenticated zero-copy entry points after HMAC-SHA256 verification. No new crate. The cap (41,943,040) leaves 2,518,528 bytes.

## P46 phase 3l: `RegExp` and `ForInIterator` hot paths

`electron/p46-js-hotpaths` (merged as `01fab32c4` on `b8131a534`): the release `electron.exe` of its tested tree (`067df503c`) is 39,462,912 bytes, +38,400 bytes over `f16caa8f0` (39,424,512): in `boa_engine`, stepping `ForInIterator` through unboxed `Stepper::ForIn` (eliminating per-loop `next` `NativeFunction` and per-key `{ value, done }` result objects), adding an ordinary-object shape-guarded fast path (with JIT `advance_quietly`, terminal non-enumerable prototype skip, and exact deopt on mutation); and in `RegExp`, sharing compiled `regress::Regex` via `Rc<Regex>`, eliminating per-codepoint `Vec` allocation in non-Unicode pattern compilation, stack-widening short Latin-1 subjects (`<= 128` bytes), and adding prototype-slot-guarded fast paths for `get_flags`, `test`, `@@match`, and `@@replace` (skipping temporary match arrays, keeping Latin-1 via `CommonJsStringBuilder`, and returning the original string on no-match). No new crate. The cap (41,943,040) leaves 2,480,128 bytes.

## P46 phase 3m: persistent custom-property overlays, `CustomsPool`, `Touch::Style`, and O(N) sibling reach

`electron/p46-style-reach` (merged as `b0f4e42a6` on `b813c025e`): the release `electron.exe` of its tested tree (`be13de7f5`) is 39,497,216 bytes, +34,304 bytes over `01fab32c4` (39,462,912): in `verve-dom`, replacing flat clone-on-write custom-property maps with a persistent overlay chain (`Customs` with `OnceLock<(usize, u64)>` incremental summary, LCA/allocation-free equality, and cross-refresh weak `CustomsPool` interning), adding `Touch::Style` / `RootMode::StyleOnly` inline-style pruning guarded by `[style]` and explicit `inherit` tracking, aggregating per-parent sibling invalidation to O(N) with `+`/`~` target & direct-parent filtering, reusing bounded color/math `Memo` across refreshes, eliminating keyword/color/math cloning in `values.rs` and `post.rs`, and allowing short inline styles (`<= 4`) in `Walk::shared`. No new crate. The cap (41,943,040) leaves 2,445,824 bytes.

## P46 phase 3n: in-place layout `Step::Patch`, lazy `Located`, and on-demand `BoxQueryProvider`

`electron/p46-layout-inc` (merged as `870e25f93` on `bd66020b9`): the release `electron.exe` of its tested tree (`dbb058ff3`) is 39,518,720 bytes, +21,504 bytes over `b0f4e42a6` (39,497,216): in `verve-layout`, adding `BoxProps::same_structure`, skipping unrendered `changes.removed` nodes, merging `Paint`/`Holders`/topology-preserving container `Restyle` into in-place `Step::Patch` (`taffy.set_style` + `settled` style restoration without rebuilding `BoxTree`), gating `State::located` lazily behind `placed_fresh` so single-node `client_box`/`offset_box`/`scroll_extent`/`rect` read `state.painted` directly, and exposing `bounding_rect` / `inline_fragments`; in `verve-dom` and `verve-electron`, adding `BoxQueryProvider` and `Layout::deferred_tables` so `PageLayout` no longer copies or rebuilds whole-tree `rects`/`scroll_extents`/`fragments` maps on every layout and `client*`/`offset*` no longer compute each other. No new crate. The cap (41,943,040) leaves 2,424,320 bytes.

## P46 phase 3o: dense fast paths for `Array` (`concat`/`slice`/`forEach`) and `Function.prototype.apply`

`electron/p46-boa-array-apply` (merged as `a4623f91a` on `1c3baeb09`): the release `electron.exe` of its tested tree (`a5aaba3f3`) is 39,540,736 bytes, +22,016 bytes over `870e25f93` (39,518,720): in `boa_engine`, adding `builtins/array/fast.rs` with shape- and prototype-guarded dense fast paths for `Array.prototype.concat` (preserving `DenseI32` and handling plain non-spreadable objects), `Array.prototype.slice` (including strict-mode `UnmappedArguments`), `Array.prototype.forEach` own-element reads, and `Function.prototype.apply` / `CreateListFromArrayLike` (zero-alloc for 0 args, stack buffer for `<= 8` args, bulk copy for `> 8` args). No new crate. The cap (41,943,040) leaves 2,402,304 bytes.

## P46 phase 3p: concurrent main-script startup, async FIFO `fs.writeFile`, and 24 MiB GC initial threshold

`electron/p46-startup-async-gc` (merged as `f878acff3` on `980543e0d`): the release `electron.exe` of its tested tree (`626c2a355`) is 39,584,768 bytes, +44,032 bytes over `a4623f91a` (39,540,736): in `verve-electron` and `verve-gpui`, starting the main entry script immediately inside `Hub::start_isolate` to overlap `gpui_platform::application()` while syncing `Displays` before `AppEvent::Ready`; in `verve`, adding `src/fs/async_io.rs` to offload `fs.promises.{writeFile,appendFile}` and callback-form disk writes onto a shared FIFO `"verve-fs-io"` worker thread when a host waker is installed; and in `boa_gc`, raising `DEFAULT_THRESHOLD` from 8 MiB to 24 MiB. No new crate. The cap (41,943,040) leaves 2,358,272 bytes.

## P46 phase 3q: lazy `FontFallbacks`, BFC-scoped float dirtying, and tighter incremental layout

`electron/p46-layout-shape-fast` (merged as `621ea7125` on `6438d9695`): the release `electron.exe` of its tested tree (`50ccefdc4`) is 39,593,472 bytes, +8,704 bytes over `f878acff3` (39,584,768): in `verve-gpui`, deferring `FontFallbacks` attachment in `GpuiMeasurer` until a shaped run actually misses the primary face (distinguishing fallback variants in the high 32 bits of `FontKey` while keeping GPUI's `FontId` in the low 32 bits) with zero-allocation `Page::resolved` lookups and retaining positive installed-family probes across `add_fonts`; in `verve-layout`, scoping float re-dirtying to `float_bfc_nodes`, early-breaking `atoms::compute` when a retarget round leaves atom sizes unchanged, skipping no-op `set_style` writes in `resolve_percent_padding`/`follow_ghosts`, zero-alloc `shifted_children`, fast `decorations_of`/`propagated`/`glyph_order` paths, and refining `incremental::classify` to skip hidden un-identified SVGs/pseudos, repaint SVG child restyles without rebuilding `BoxTree`, and keep non-hoisted float layouts incremental. No new crate. The cap (41,943,040) leaves 2,349,568 bytes.

## P46 phase 3r: streaming `RegExp[@@replace]` callbacks, descriptor-free `hasOwnProperty`/`in`, and direct native calls

`electron/p46-js-replace-hasown` (merged as `829738fa7` on `123aba819`): the release `electron.exe` of its tested tree (`3cda90138`) is 39,605,248 bytes, +11,776 bytes over `621ea7125` (39,593,472): in `boa_engine`, streaming `RegExp.prototype[@@replace]` matches directly into `CommonJsStringBuilder` with a 3-element stack array for zero-capture callback replacements and reused buffers for captured matches, adding `PropertyMap::contains_key_with_slot` so ordinary `hasOwnProperty`, `Object.hasOwn`, and `in` checks skip `PropertyDescriptor` construction and value cloning, and dispatching `JsObject::call` directly to `native_function::call_native_direct` without VM stack round-trips or redundant same-realm swaps. No new crate. The cap (41,943,040) leaves 2,337,792 bytes.

## A2 size audit & release profile trimming (`diagnostics` feature + compiler-backend `opt-level = "s"`)

Measured on Windows x64 (`cargo build --offline --release -p verve-gpui --bin electron --features jit`, stripped fat LTO):

| build | bytes | MiB | `.text` | `.rdata` | delta |
|---|---|---|---|---|---|
| `electron.exe --features jit` (`diagnostics` off, prior `[profile.release]`) | 49,631,744 | 47.33 | 35.40 MiB | 10.12 MiB | — |
| **`electron.exe --features jit` (`diagnostics` off + backend `"s"`)** | **46,865,408** | **44.69** | **32.99 MiB** | **9.91 MiB** | **-2,766,336 B (-2.64 MiB, -5.6%)** |
| `verve.exe --features jit` (all default features incl. `sqlite`, `napi`, `wasm`, `typescript`, `diagnostics`) | 35,522,560 | 33.88 | — | — | -289,792 B vs 35.81 MiB baseline |

Changes:
- Gated `VERVE_TRACE_STARTUP`, `VERVE_TRACE_MEMORY` (including 519-line `memtrace_os.rs`), and `VERVE_JS_PROFILE` behind the `diagnostics` Cargo feature (on by default in `verve` / `verve-electron`, off by default in shipping `verve-gpui`'s `electron` binary; opt in via `--features jit,diagnostics`).
- Removed `[profile.release.package.*]` `opt-level = 3` overrides for off-thread JIT compiler crates (`cranelift-codegen`, `cranelift-frontend`, `regalloc2`, `boa_mir`, `boa_masm`, `boa_ast`) and the top-level `image` umbrella crate (which pulls unused format decoders via `gpui`), letting them inherit `opt-level = "s"` while keeping all runtime hot paths (`boa_engine`, `boa_parser`, `boa_heap`, `boa_regex`, `boa_string`, `regress`, `wasmi`, `sha2`/`hmac`/`digest`, `png`, `zune-jpeg`, `image-webp`, `flate2`, `gif`, `tiny-skia`) at `opt-level = 3`.
- Extended `scripts/size-report.{ps1,sh}` with `-Package` / `--package` for measuring `verve-gpui`'s `electron` directly.
- Remaining gap to the 40 MiB target (~4.69 MiB) is dominated by Cranelift 0.135 + `cranelift-assembler-x64`, transitive `image` codecs pulled by the `gpui` fork, and `icu_segmenter_data`.
