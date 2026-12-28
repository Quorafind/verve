# Verve performance and startup: P42 report

First version, written in phase 1 of [P42](packages/P42-perf-startup.md); phase 2a fills the
startup, memory, idle CPU, IPC, scroll and trace figures from the first central run (Verve at
phase 1, 78436b76d). Only what that run reported is filled; cells it did not report stay empty.

Targets under test (README, section 1): cold start to first frame with a warm code cache at most
250 ms; one window idle at most 60 MB; `ipcRenderer.invoke` round trip p50 at most 0.2 ms; a
2000-row list scrolling at 60 fps. Each is judged against real Electron 39.8.10 running the same
app on the same machine.

## Machine, versions and configuration

Fill in at the central run (each script also writes `E:\verve-test\p42\raw\env-<label>.json` and
prints a `# env:` line with the same facts).

| | |
|---|---|
| Date | 2026-11-28 (first central run) |
| OS | Windows 10 Enterprise LTSC 2021 10.0.19044 (as in `perf-baseline.md`; confirm) |
| CPU, memory | Ryzen 9 7950X, 16 cores / 32 threads, 128 GB (as in `perf-baseline.md`; confirm) |
| Display | 60 Hz (scroll read it as 60 fps) |
| Other load | CPU load 11-32 % at the start of each script: the machine was not fully quiet |
| Rust | 1.95.0 |
| Verve | commit 78436b76d; `cargo build --release -p verve-gpui --bin electron --features jit` (the Electron build, JIT on); `electron.exe` size |
| Electron | 39.8.10 (`electron.exe` from the npm package `electron@39.8.10`) |
| Scripts | Windows PowerShell 5.1; each runs one process tree at a time; profiles under `E:\verve-test\p42\profiles` |

How numbers are taken: every script starts one process, watches its whole tree, and reports the
best and the median of N runs (N in the table). Where a run fails (no first frame in 30 s), the run
count reads `n/N` and the script prints a `#` line saying which. Differences under about 5% between
two runs of the same script on the same machine are noise until the central run measures the
spread; it should say how large it was.

## Measures

All scripts take `-Runtime verve|electron` and `-Exe <path to electron.exe>`, print markdown table
rows that go into the tables below as they are, and write their raw samples under
`E:\verve-test\p42\raw\`. `-Label` names the files (default: the runtime); `-OutDir` moves them.

### Startup: launch to first frame

- **What.** Wall time from just before `CreateProcess` to the first `requestAnimationFrame`
  callback of electron-quick-start's page. The page is `apps/startup` (quick-start's `index.html`,
  `renderer.js` and `styles.css` unchanged; its preload also sends `Date.now()` over IPC from the
  first frame callback after `DOMContentLoaded`; its `main.js` writes the stages to a file and
  quits). Both runtimes run the same files; the definition of first frame is the same for both.
- **How.** The page's `Date.now()` minus the script's `Date.now()` taken before starting the
  process (both are the system clock in milliseconds). The main process also records, as epoch
  milliseconds, the start of its script, `ready`, the window being created, `did-finish-load` and
  `ready-to-show`, so the table shows where the time went in both runtimes. `cold` is a new
  `--user-data-dir` for every run; `warm` is one profile filled by an unmeasured run; Verve also
  has `warm-nojit` (warm, `VERVE_JIT=0`). 15 runs each.
- **Command.** `scripts\temporary\electron-bench\startup.ps1 -Runtime verve -Exe <electron.exe>`
- **Raw.** `raw\startup-<label>-<config>.json`: every run's stages in ms after launch.

### Memory

- **What.** The working set of the whole process tree, summed (Electron's browser, GPU, renderer
  and utility processes; Verve's one process), and private bytes alongside, since the working set
  counts shared pages once per process.
- **How.** `apps/startup` stays up for 10.5 s after its first frame. A thread samples the tree
  every 5 ms (Toolhelp snapshot, `GetProcessMemoryInfo`, with `timeBeginPeriod(1)`) from launch
  to exit. Reported: the peak over the run, the sum at the first frame (the sample nearest the
  main process receiving it) and the sum 10 s later. One unmeasured run fills the profile; 5 runs.
- **Command.** `scripts\temporary\electron-bench\memory.ps1 -Runtime verve -Exe <electron.exe>`
- **Raw.** `raw\memory-<label>-<config>-<run>.csv` (epoch ms, working set, private bytes, processes).

### IPC

- **What.** 10,000 awaited `ipcRenderer.invoke` round trips for each of three payloads: nothing, a
  1 KB object, a 64 KB `Uint8Array`, echoed by `ipcMain.handle`. The page has Node integration (as
  `tests/electron/apps/ipc`), the window is hidden, nothing opens a socket. 500 warm-up calls per
  payload are not counted.
- **How.** The page times each call with `performance.now()` and reports p50, p95, p99, and the mean
  (total over count). Chromium rounds `performance.now()` to 100 microseconds in a page that is
  not cross-origin isolated, so Electron's p50 for a fast call reads 0.0 or 0.1 ms; the mean is
  exact. The table gives the median over 3 runs of each figure.
- **Command.** `scripts\temporary\electron-bench\ipc.ps1 -Runtime verve -Exe <electron.exe>`
- **Raw.** `raw\ipc-<label>-<config>-<run>.json`: every call's time.

### Scroll

- **What.** Presented frames, dropped frames and the 95th percentile of frame time over 5 s of
  steady wheel input on 2000 rows (`apps/scroll`, `list2000`'s page), 1280 x 720.
- **How.** The script posts one `WM_MOUSEWHEEL` notch every 32 ms to the window (P33's method; the
  mouse is not touched) after a 3 s settle. The page records the time of every
  `requestAnimationFrame` callback from its first scroll event for 5 s. Presented = callbacks;
  dropped = for each gap longer than 1.5 display intervals, `round(gap / interval) - 1`, summed;
  p95 = the 95th percentile of the gaps. This is the same measurement for both runtimes, but it is
  "time between frames a page was asked for", not "time to build a frame". For Verve,
  `VERVE_FRAME_STATS=1` also logs the shell's own build time every 240 frames; the script keeps
  the lines and reports the median of their p95. If the page's title does not move in the first
  second the script says the wheel did not arrive; rerun with `-WheelInput sendinput`, which
  moves the real cursor and turns the real wheel (nothing else may be touched meanwhile).
  3 runs.
- **Command.** `scripts\temporary\electron-bench\scroll.ps1 -Runtime verve -Exe <electron.exe>`
- **Raw.** `raw\scroll-<label>-<config>-<run>.json` (callback times) and, for Verve,
  `...stderr.txt`.

### Idle CPU

- **What.** CPU time (kernel + user) of the whole tree over 10 s with the window of `apps/startup`
  shown and no input.
- **How.** From 2 s after the first frame (the load is over), `GetProcessTimes` of every process
  of the tree at the start and the end of the 10 s window; the difference is summed. 5 runs.
- **Command.** `scripts\temporary\electron-bench\idle-cpu.ps1 -Runtime verve -Exe <electron.exe>`
- **Raw.** `raw\idle-cpu-<label>-<config>.json`.

### Code cache

- **What.** Whether the code cache hits on the second start of the same app: the main process's
  CommonJS (`cjs_hits`) and the renderer's ES modules (`hits`).
- **How.** `apps/startup` runs twice on one `--user-data-dir` with `VERVE_TRACE_STARTUP=<file>`;
  each isolate writes its `code_cache_stats()` as it ends.
- **Command.** `scripts\temporary\electron-bench\code-cache.ps1 -Exe <electron.exe>` (Verve only).
- **Finding, from reading the code (not yet run).** Neither can hit in this phase, whatever the
  second run does, for reasons that belong to P42's step 2:
  1. Nothing in `verve-electron` or `verve-gpui` sets a cache directory: no call to
     `set_code_cache_dir_with_user_secret` exists, the `code-cache-env` feature that reads
     `VERVE_CODE_CACHE` is not on in the Electron build (`verve` is taken with `wasm` only), and
     the default folder of P67 is `verve run`'s (`src/cli.rs`). Every isolate's stats are `None`,
     and the script prints `off`.
  2. After step 2 wires a directory, the main process's `main.js` is loaded with `run_module`
     and `require` and can hit as CommonJS (P62). The renderer cannot hit as ES modules for
     quick-start: its page script is a classic `<script>`, which the design leaves out of the
     cache, and its preload is not an ES module. The package's acceptance asks for renderer ESM
     hits; quick-start has no ES module to hit. The acceptance needs an app with
     `<script type="module">`, or to say CJS for the preload, once it is known how the preload is
     loaded.

### Trace (critical path)

- **Command.** `scripts\temporary\electron-bench\trace.ps1 -Exe <electron.exe>` (Verve only): 9 warm runs
  of `apps/startup` with `VERVE_TRACE_STARTUP`, and the median of each stage. See below.

## Results

Paste each script's rows. The tables carry the script's own header.

### Startup (ms)

| Measure | Runtime | Config | Runs | Best (ms) | Median (ms) | Median ms after launch: main script, ready, window created, did-finish-load, ready-to-show |
|---|---|---|---|---|---|---|
| startup | verve | cold | | 364 | 395 | |
| startup | verve | warm | | 351 | 395 | 247, 249, 249, 259, 375 (trace medians) |
| startup | verve | warm-nojit | | 348 | 369 | |
| startup | electron 39.8.10 | cold | | 499 | 531 | |
| startup | electron 39.8.10 | warm | | 489 | 534 | |

### Memory (MB)

| Measure | Runtime | Config | Runs | Best peak (MB) | Median peak (MB) | Median working set at first frame, after 10 s idle (MB); median peak private (MB); most processes |
|---|---|---|---|---|---|---|
| memory | verve | warm | | | 71.5 | private 100; 1 process |
| memory | verve | warm-nojit | | | | |
| memory | electron 39.8.10 | warm | | | 303.7 | private 197; 4 processes |

### IPC (ms)

| Measure | Runtime | Config | Payload | Runs | p50 (ms) | p95 (ms) | p99 (ms) | Mean (ms) |
|---|---|---|---|---|---|---|---|---|
| ipc invoke | verve | warm | empty | | 0.070 | 0.133 | 0.330 | |
| ipc invoke | verve | warm | object-1KB | | | | | |
| ipc invoke | verve | warm | bytes-64KB | | | | | |
| ipc invoke | verve | warm-nojit | empty | | | | | |
| ipc invoke | verve | warm-nojit | object-1KB | | | | | |
| ipc invoke | verve | warm-nojit | bytes-64KB | | | | | |
| ipc invoke | electron 39.8.10 | warm | empty | | 0.1 | 0.3 | 0.6 | |
| ipc invoke | electron 39.8.10 | warm | object-1KB | | | | | |
| ipc invoke | electron 39.8.10 | warm | bytes-64KB | | | | | |

### Scroll

| Measure | Runtime | Config | Runs | Presented frames in 5 s | Dropped frames | Frame time p95 (ms) | Frames per second | Scrolled (px); Verve shell build p95 (ms) |
|---|---|---|---|---|---|---|---|---|
| scroll | verve | warm | | 300 (60 fps) | 0 | 20.4 | 60 | |
| scroll | verve | warm-nojit | | | | | | |
| scroll | electron 39.8.10 | warm | | 300 (60 fps) | 0 | 16.8 | 60 | |

### Idle CPU

| Measure | Runtime | Config | Runs | Best (CPU ms per 10 s) | Median (CPU ms per 10 s) | Median share of one core (%); processes at the end |
|---|---|---|---|---|---|---|
| idle cpu | verve | warm | | | 47 | 0.47 |
| idle cpu | verve | warm-nojit | | | | |
| idle cpu | electron 39.8.10 | warm | | | 0 | |

### Code cache (second start, same profile)

> 状态更新（2026-12）：下表为 P42 第一阶段（接线前）的历史基线记录。主进程 CJS、渲染器 ESM 与经典 `<script>`（外链及 ≥4 KiB 内联脚本）的代码缓存已在 P42 2a / P46 全面接线（`crates/verve-electron/src/hub/code_cache.rs`）；剩余待补项为 `preload.rs` 代码缓存接线与多渲染器并发 flush 保护。

| Measure | Runtime | Run | Isolate | Code cache |
|---|---|---|---|---|
| code cache | verve | 1 | main | |
| code cache | verve | 1 | renderer 1 | |
| code cache | verve | 2 | main | off |
| code cache | verve | 2 | renderer 1 | off |

### The four targets

| Target | Verve | Electron 39.8.10 | Met? |
|---|---|---|---|
| Cold start to first frame, warm code cache, at most 250 ms | 395 ms (no code cache yet) | 531 ms | no |
| One window idle, at most 60 MB | 71.5 MB peak | 303.7 MB | no |
| `invoke` round trip p50, at most 0.2 ms | 0.070 ms | 0.1 ms (rounded) | yes |
| 2000-row scroll at 60 fps | 60 fps, 0 dropped | 60 fps, 0 dropped | yes |

## Critical path of startup

Set `VERVE_TRACE_STARTUP=1` (standard error) or `=<file>` (appended to) and the `electron` binary
writes, as it ends, one line:

```
verve-trace points init=<us> main_script_start=<us> app_ready=<us> create_window=<us> ...
```

in microseconds since the operating system created the process (`GetProcessTimes`; on Linux and
macOS since the first thing `main` does), and, as each isolate ends, one line of its code cache's
counters: `verve-trace code-cache main ...` and `verve-trace code-cache renderer <id> ...`. The
first time each stage is reached is kept. Off, a stage costs one relaxed load and a branch: no
allocation, no formatting, no lock (`crates/verve-electron/src/trace.rs`). The stages, in the order
the first window goes through them:

| Stage | Taken | Thread |
|---|---|---|
| `init` | `main`, first line (how old the process already is: loader, runtime start) | OS |
| `main_script_start` | `MainGuest::run_script`, just before the app's entry runs | main isolate |
| `app_ready` | `app::ready`, before `ready` is emitted | main isolate |
| `create_window` | `new BrowserWindow`, before the page's isolate is made | main isolate |
| `renderer_realm` | end of `RendererGuest::new`: realm, document, `electron` module, preload prepared | renderer |
| `document_fetched` | the document is committed (`LoadEvent::Committed`) | renderer |
| `preload_done` | the preload has run | renderer |
| `dom_content_loaded` | `LoadEvent::DomContentLoaded` | renderer |
| `did_finish_load` | `webContents` says `did-finish-load` | main isolate |
| `ready_to_show` | the window says `ready-to-show` | main isolate |
| `first_present` | the shell's first frame of the window while it is shown (`Reporter::painted`); it is a frame of the window's page view, which may draw a display list the page has not published yet | OS |

Phase 2a adds finer points inside the two long gaps (they sit on three threads, so "since the stage before" in `trace.ps1` is only meaningful within one thread):

| Stage | Taken | Thread |
|---|---|---|
| `args_parsed` | `main`, after the command line is parsed | OS (main thread) |
| `booted` | `launcher::boot` returned: archive open, Hub made | OS |
| `shell_platform` | `gpui_platform::application()` returned: GPUI platform, fonts, devices | OS |
| `shell_running` | GPUI calls the shell's start closure | OS |
| `shell_ready` | the shell is listening, just before `Hub::start` | OS |
| `main_spawn` | `Hub::start`, before the main isolate's thread is made | OS |
| `main_thread` | `MainGuest::new`, first line | main isolate |
| `main_runtime` | `Runtime::new` done | main isolate |
| `main_guest_ready` | Node globals and electron state installed | main isolate |
| `main_run` | `MainGuest::run`, first job | main isolate |
| `shell_create_window` | shell takes `CreateWindow` | OS |
| `window_opened` | `open_window` returned (HWND, swap chain, GPU device) | OS |
| `window_shown` | window shown and first frame asked for | OS |
| `renderer_thread` | `RendererGuest::new`, first line | renderer |
| `renderer_runtime` | page `Runtime::new` done | renderer |
| `first_resolve` | layout's first font family resolve | renderer |
| `first_shaped` | layout's first shaped text run | renderer |
| `layout_finished` | layout's first `finish_layout` | renderer |
| `first_list` | window handed the first display list | OS |
| `first_draw` | first draw of the window's view, shown or not | OS |

The path as the code has it:

1. The OS thread starts the shell (GPUI) and, when the shell is listening, `Hub::start` spawns the
   main isolate; `AppEvent::Ready` queues right behind the entry script, so `app_ready` follows
   `main_script_start` directly and does not wait for GPUI to be up (P42 section 4 asks to measure
   whether it should).
2. The entry (`main.js`) calls `app.whenReady().then(createWindow)`. `new BrowserWindow` makes the
   window's ids, then `Hub::create_renderer` spawns a thread that builds the page's realm:
   `Runtime::new`, the `electron` module, `verve_dom::install`, the layout. Nothing is prepared in
   advance: the pool of section 3 does not exist yet, so `renderer_realm - create_window` is the
   cost of a cold realm.
3. `loadFile` fetches the document, then commits it; the preload runs before the page's scripts;
   `DOMContentLoaded` and `load` follow. The page's scripts are classic and are parsed and
   compiled on every start (no code cache is set).
4. Layout and the display list go to the shell as a published view; the shell draws, which is
   `first_present`, and tells the main process `FirstPaint`, which lets `ready-to-show` be said.

The measured medians go in this table (from `trace.ps1`):

| Stage | Median ms since process creation | Median ms since the stage before |
|---|---|---|
| init | 30.4 | 30.4 |
| main_script_start | 246.9 | 216.5 |
| app_ready | 249.2 | 2.4 |
| create_window | 249.4 | 0.1 |
| renderer_realm | 258.1 | 8.7 |
| document_fetched | 259.2 | 1.1 |
| preload_done | 259.2 | 0 |
| dom_content_loaded | 259.2 | 0 |
| did_finish_load | 259.2 | 0 |
| ready_to_show | 375.3 | 116.0 |
| first_present | 375.3 | 0 |

"Since the stage before" subtracts medians in the table's order; stages on different threads can
overlap, so a negative or small figure means overlap, not a faster stage.

## Phase 2a: what changed and what it gained

Warm-start median of the page's first `requestAnimationFrame` (`startup.ps1`, 15 runs, same
machine, load 14 to 29 %): phase 1 **395 ms**; the phase 2a result (fix of `ed7f296db`, GPU warm-up on, `main_script_start` 189 to 191 ms, `first_present` 285 to 289 ms) is **289 ms** median (best 271), 306 (296) with `VERVE_GPU_PREWARM=0`, against Electron's 486 to 531 ms; at checkpoint 2, with the changes below (script then still run early), **283 ms** (best 255); the full bench of `beafa6b7a` on a busier machine (load 40 to 53 %) 305 (275), so read these as upper bounds and re-measure after the fix;
Electron 39.8.10 531 ms. Numbers are the central runs of the coordinator, not measured by the
agent.

| Change | Commit | Effect, measured |
|---|---|---|
| Make the main isolate at boot; hold the app's script until the shell listens | `1aad99551`, corrected in the commit after `beafa6b7a` | First version also ran the script at about 30 ms, which broke apps that reach `screen`, a window or the menu at the top level of their script (the page's text measurer is set by the shell: panic, exit 101). The script now waits for the shell, as before; only the isolate's own setup (`Runtime::new`, Node globals, the `electron` API, about 4 to 12 ms) overlaps GPUI's start. The 84 ms the first version was credited with was not this change (a 6 ms chain cannot save it); what the early script start gained is not measured and is expected to be a few ms |
| Warm the GPU driver on a thread (`VERVE_GPU_PREWARM=0` turns it off) | `14f322b64` | `shell_running` 221 to 203-209 ms; startup median 311 to 283 ms (about 28 ms) |
| Warm GPUI's text system on a thread | `0f3905549`, dropped in `a98a62ee9` | none: the renderer's first shaping stayed 46 to 53 ms after the warm-up had ended. Removed |
| JIT at startup | none | not on the critical path (the JS side finishes before the window is shown); no change, the default stays on |

The critical path now (medians, ms since process creation, warm-up on): `init` 27, `shell_platform`
74 (`WindowsPlatform::new`: DirectWrite, platform window), `shell_running` 203-209 (`attach_gpu`:
DXGI factory, `D3D11CreateDevice`, DirectWrite's GPU state, vsync thread, about 130 ms), then on
the OS thread `window_opened` +30, `native_shown` +30 (`ShowWindow` and `SetForegroundWindow`
with GPUI's blank first draw inside), then the first display list and `first_present` at about
280-300. The renderer's chain (realm 8 ms, first resolve to first shaping about 46 ms, layout done
at about the time the window is shown) meets it there. Where the 46 ms of the first shaping go is
not known: the trace has `resolve_done`, `metrics_done` and `shape_start` for the next run.

### Code cache, as wired in phase 2a

- Directory: `<userData>/Code Cache/verve/<generation>/main/` for the main process and `.../renderer/` for the pages (`hub/code_cache.rs`); one pack each. A shared pack lost the main process's entry on about one run in four on the second start: a flush reads the pack, merges, writes a temporary file and renames it, with no lock, and the main process and a page flush at the same moment as the run ends (a rename can also fail while the other has the pack open), so the last to rename drops the other's new entry and there is no later flush. Pages still share the renderer pack among themselves; a lost update there costs one recompile. A note for a later package (not done, no kernel change here): `write()` in `src/code_cache.rs` could retry the rename a few times and re-merge after a failed or raced rename when it runs at shutdown, or hold a lock file around read, merge and rename. Where `<userData>` is
  `--user-data-dir` or the default of the app's name, so on `C:` only when the user's profile is.
  The user's secret stays in `%LOCALAPPDATA%\Verve`, as `verve run` has it.
- Generation: 16 hex digits of the `app.asar` header's SHA-256, else `dev`. The two role directories are in one generation directory
  (`main` and `renderer`). Once the first window says `ready-to-show`, a thread deletes the
  other generations' directories after 3 s; `dev` is emptied at start when it holds over 64 MiB.
  (P67's eviction deletes files inside one directory; whole old generations are removed with
  `remove_dir_all`.)
- Both isolates call `flush_code_cache()` as they end. `VERVE_CODE_CACHE=0` keeps none; a hub that
  was not launched (a test's) has none.
- Test: `crates/verve-electron/tests/code_cache_isolates.rs` flushes two runtimes at once for four
  rounds and checks nothing is refused and both modules are read back. **Written, compiled
  (`cargo check --tests`) and not run**: the agent does not run tests.
- Acceptance: not yet shown. `code-cache.ps1` runs `apps/startup-esm` (quick-start plus
  `<script type="module" src="./page.mjs">` importing `./describe.mjs`) twice on one profile; the
  second run should say `cjs_hits` for `main` and `hits` for `renderer 1`. Not run.
- Not done: the renderer pool (package step 3). The renderer's realm takes 8 ms and is not on the
  critical path, so it would gain nothing today.

## Phase 2b: the memory trace

`VERVE_TRACE_MEMORY=1` (standard error) or `=<file>` (appended to) writes one `verve-mem` line of
`name=value` pairs at the start of the process, every second, and at exit (`kind=start|tick|exit`,
`t_ms` since the trace began). Off, each part costs one relaxed atomic read. Bytes unless the name
says otherwise.

| Pairs | Counted by | What |
|---|---|---|
| `ws`, `ws_peak`, `private`, `threads` | the operating system | the process's working set, its peak, private bytes, thread count |
| `heaps`, `heap_allocated`, `heap_committed` | `HeapSummary` of every process heap | what the allocator has handed out and holds (the default allocator is the process heap) |
| `ws_exe`, `ws_dll`, `ws_private`, `ws_mapped` | a walk of the address space with `QueryWorkingSetEx` | the working set by kind: the program's own image (the 38 MB `electron.exe`), other images, private memory, mapped files and sections (what the graphics stack shares); `commit_*` is the committed size of each; `ws_dll_<name>` the fifteen biggest other images |
| `main.*`, `renderer_<id>.*`: `gc_bytes`, `gc_allocated`, `gc_collections`, `gc_reclaimed`, `gc_moved` | `Runtime::heap_stats()` on the isolate's thread | the isolate's heap: live bytes, bytes ever allocated, collections, bytes reclaimed, objects moved |
| `cc_index_entries`, `cc_used_entries`, `cc_pending_entries`, `cc_pending_bytes` | `Runtime::code_cache_memory()` | the code cache pack's index and the entries compiled and not yet written (the pack's code is read an entry at a time and not kept) |
| `renderer_<id>.`: `dom_nodes`, `boxes`, `holders`, `items`, `item_bytes`, `chunks`, `rasters`, `vectors`, `shaped_runs`, `shaped_run_bytes`, `canvas_bytes`, `image_source_bytes` | `LayoutEngine::memory()` | the document the page was laid out from, the box tree, the display list (items by their own size, not what they point to), layout's cache of shaped runs, the canvases' pixels and the pictures' encoded bytes the snapshot holds |
| `renderer_<id>.`: `img_decoded(_bytes)`, `img_vectors(_bytes)`, `img_surfaces(_bytes)`, `img_inflight` | `PageImages` | the decoded pictures, SVG texts and canvas surfaces the page keeps for the shell |
| `pictures_<n>.*` | the window's `Pictures` | what the window hands GPUI: gradients, page pictures (each a copy of what the page decoded), SVGs, those given up and not yet released |
| `renderer_<id>.`: `style_nodes`, `style_maps`, `style_distinct`, `style_entries`, `style_bytes`, `style_distinct_bytes`, `box_bytes` | `Computed::memory()`, `LayoutEngine::memory()` | the computed styles (each a `HashMap<String, String>`): nodes with one, maps by identity, maps by content (what sharing equal ones would keep) and their estimated bytes; the box tree's own size |
| `thr_<name>`, `thr_@<module>` | the thread's own name (`GetThreadDescription`), else the module of its start address | how many threads of each kind (names without their trailing number) |
| `shell_text.*` | `GpuiMeasurer::memory()` | fonts, metrics and shaped runs the shell's text system holds for the pages |

`cargo build --features alloc-trace` (of `verve-gpui`, the `electron` binary; off by default) installs
a counting global allocator: each allocation carries a 16-byte header with the thread that made it,
so a free on another thread takes the bytes from the allocator's own thread. The trace then has
`alloc_<thread kind>` (live bytes), `allocpeak_<thread kind>` (the most that kind had at once;
a sum of per-thread peaks, which may not coincide) and `alloc_total`, by the names of the census
(`renderer`, `main`, `electron-main`, `@nvwgf2umx.dll`, `ended` for threads gone). It is for trace
runs only: the header and the atomics change timings.

The allocator also counts by phase (`verve::alloc_tag`, one write to a thread-local to set): under
`alloc_<kind>_<tag>` and `allocpeak_<kind>_<tag>` (over 64 KB), where the tag is the phase that
made the allocation: `script` (scripts and everything not tagged, including the DOM they build and
Boa's own memory), `parse` (the HTML parser), `cascade` (computed styles), `tree` (layout's box
tree), `settle` (taffy and inline formatting), `place_list` (places, chunks, the display list).
The phase of an allocation is not that of its free, so a tag's live bytes are what its phase made
and something still holds.

Idle counters, as running totals on every line (a rate is the difference of two lines):
`wake_main_idle`, `wake_main_jobs`, `turn_us_main` (turns of the main isolate with no job, with
jobs, and the microseconds spent in turns), the same for `renderer`, `paints` (the shell painted a
page), `shell_draws` (the shell took what pages published), and `cpu_ms_<kind>` (the processor
time of the threads of each kind of the census, of those alive). `VERVE_ISOLATE_IDLE_MS=<ms>` sets
the isolates' longest idle sleep (default 500) to measure what fewer wakes save.

An isolate says its figures when it next runs after a second (an idle isolate runs about twice a
second), so they may be up to 1.5 s old; the shell's pictures are as of the last frame drawn.

What is not counted: GPUI's glyph and sprite atlases, its line-layout and glyph caches and the
GPU driver's memory (they are inside GPUI and the driver; `ws_mapped` and the `ws_dll_*` of the
driver show what they take of the working set), the stacks of threads, and the windows'
echo measurers. What the process's working set holds beyond the counted parts is the difference.

### The floor under the 60 MB target (quick-start page, steady, after the memory trace of phase 2b)

Central run on the Ryzen 9 7950X with an NVIDIA GPU, release build, working set 72 to 73 MB:

| Part | MB | Verve's to cut? |
|---|---|---|
| System and driver images resident (`ws_dll`; the NVIDIA D3D11 driver 9.5, its compiler 4.6, ntdll, combase, dwrite, kernelbase) | 36 | no: every Direct3D process pays them; Electron's GPU process too |
| The program's own image, pages touched (`ws_exe`, of 37 committed) | 10 | partly: fewer touched pages (less startup code run, smaller binary) |
| Private memory (`ws_private`) | 24 | of which Verve's Rust allocations are 7.9 (renderer 4.4, main 2.2, shell 1.3, `alloc-trace`); about 11 of the 18.8 MB process heap is allocated by the driver, DirectWrite and COM |
| Mapped files and sections (`ws_mapped`) | 2.6 | no |

So on this machine, with this driver, about 36 + 11 MB of the 73 are the graphics stack's and cannot be
reached from Verve; what Verve holds (about 8 MB of its own allocations and about 10 MB of image
pages) leaves 60 MB reachable only if the driver's resident part is as small elsewhere. A machine
with another GPU driver (Intel, AMD) has other images of other sizes; the driver is the unknown, and
the trace's `ws_dll_<name>` shows it per run. The working set is not trimmed with `EmptyWorkingSet`:
a page that faults back is no saving. The steady state of a long page is another matter: list2000's
renderer holds 89 MB of its own (see the allocator figures), and that is Verve's to cut.

## Phase 2b: the record

What the phase set out to do, and what is left. Measured on the central machine (Ryzen 9 7950X,
Windows 10, an NVIDIA driver), release build, list2000 (16k nodes, about 10k boxes) for the page's
memory and the quick-start page for the floor and the idle.

### list2000's memory

| Build measured | ws_peak (MB) | Renderer live, steady / peak (MB, alloc-trace) | What gave it |
|---|---|---|---|
| phase 2a (e6788b3af) | 256 | 89 / 177 | |
| 86afbb142: equal computed styles share one map (02cd975d2) | 207 | 89 / 177 (by thread) | styles 17.6 to 0.9 MB |
| c84912cae: a full layout lets go of the old tree before it builds the new one (773d7d001); the box vector is shrunk (c84912cae) | 156 | 80 / 133 | the old and new trees no longer held together: each layout phase had peaked at twice its steady size |
| c9bcc6f60: the taffy tree is made at its final size (f1a342e93); text vectors are shrunk (d51b40240) | 157 | 72 / 107 | no doubling slack; ws_peak did not move, the renderer's own bytes did |
| d5a03cec5: a box keeps a copy of its taffy style only when layout changes taffy's | 147 | 65 / 98 | about 5 MB: the 500-byte style of each of the 10k boxes, held twice |

Each row is one central run of the build named, the normal build for ws_peak and the `alloc-trace` build for
the renderer's bytes. The commits within one row were not run apart.

The renderer's live bytes (`alloc-trace`): **89 MB steady and 177 MB peak at the start of the phase;
65.2 MB steady and 97.9 MB peak now.** Steady by tag after the last change (MB): tree 20.7 (it was
25.9; taffy's nodes are counted with it), settle 13.3, ifc 8.3, parse 7.9, place_list 6.6, script
5.9, cascade 2.2, props 1.2. What is left is the page's own: the DOM and the parse (script, parse,
cascade) are 16 MB, the layout (tree, settle, ifc, props) 43 MB for 10k boxes and their text, the
display list 6.6 MB. The peak is the layout's: a full relayout holds the old tree's inline contexts
while the new ones are made.

### The floor under 60 MB

Of the quick-start page's 73 MB, 36 MB are the images of system and driver DLLs (the NVIDIA driver
14 MB), about 11 MB of heap are the driver's, DirectWrite's and COM's, the exe's touched pages are
about 10 MB, and Verve's own allocations about 8 MB. 103 of the 119 threads are the driver's. So the
60 MB target is out of reach from Verve's side on this machine: what Verve holds is about 18 MB, the
rest is the graphics stack's, and a machine with another GPU driver has another floor. The three
proposals below are what could lower it.

### Idle CPU

Counted, not guessed: the isolates' turns are 8 ms in 10 s, so the 500 ms idle beat is left as it is.
The cost is a `WM_PAINT` sixty times a second that GPUI's vsync thread asks for with nothing to
draw (the main thread's 47 ms and the `VSyncProvider` thread's 30 ms in 10 s). It is the fork's, and
the proposal is below. Verve's pump, paints and draws are all 0 in the idle window.

### Scroll (list2000, posted wheel, 5 s)

Good except for outliers. The shell's own figures over three warm runs: frames apart p50 16.6 ms,
p95 17.7 to 18.3 ms, a frame built in 0.3 to 0.85 ms; the page-measured p95 22.0 ms and 2 dropped
frames come from one or two frames in 300:
- A gap of about 80 ms with the shell thread idle (`pump` 1 ms, `built` 0): GPUI did not paint, and
  nothing Verve runs was in the way. It is the platform's (the start of the scroll after a pause,
  the compositor, or the vsync thread's own wait); a change to the vsync loop would touch it, and
  the first thing to try is the same proposal, since a window that is not invalidated every vsync
  has no frame cadence to lose, and one that is asked for a frame gets it at once. Not shown to be
  the cause; to see it, `VERVE_TRACE` with the frame timestamps beside the `VSyncProvider`'s waits.
- A gap of 54 ms with a 35 ms `Shell::process` turn. A turn of that length is a view handover. Each
  list the renderer publishes was walked whole on the shell thread to find the `-webkit-app-region`
  hitboxes (`app_region::regions_of` places every hitbox of 10k boxes and allocates the result); it
  now looks for one first, which nearly every page has none of. That is the one cost in the handover
  that grows with the page; it was not measured alone, so the 35 ms is not shown to be it.
- Gaps of 25 to 32 ms with a 3 to 5 ms pump: minor.

`VERVE_FRAME_STATS=1` names each frame gap over 25 ms and what the shell thread did in it.

### What is left, and whose it is

All three are in the GPUI fork and are gathered in the next section; Verve cannot make them from
outside: `attach_gpu` and the driver's threads (memory floor and startup), and the vsync
invalidation (idle CPU, and perhaps the scroll outlier).

## Proposals for the GPUI fork (Quorafind/zed-c, rev e679b519)

The three together (details after the table):

| Proposal | Expected effect | Risk |
|---|---|---|
| `attach_gpu()` off the start of `WindowsPlatform::run` | about 130 ms of startup (`shell_platform` to `shell_running`, 160 ms) | a window opened before the devices exist must wait for them; `generate_creation_info` unwraps `directx_devices`; every caller that assumes devices at launch |
| `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS` in the fork's `D3D11CreateDevice` | fewer of the driver's 103 threads: their stacks and idle wakes, perhaps a part of the 11 MB of driver heap | draw-heavy frames may take longer on the OS thread, since the driver stops building commands and compiling shaders on its own threads; driver dependent, so to be measured per vendor |
| invalidate a window on vsync only when a frame is wanted | idle CPU from about 80 ms in 10 s (main thread and `VSyncProvider`) to near 0, as Electron; also frees the vsync thread from `DwmFlush` while nothing moves | a frame that is wanted and not flagged is lost, so every source of a frame must set the flag (dirty window, `on_next_frame`, animation frames, input, resize, device loss, an expose); the first frame after a long pause starts one vsync later |

**Idle: a `WM_PAINT` on every vsync (this is the idle CPU).** Measured on the quick-start page, window
shown, 9.5 s from 3 s after the first frame (`VERVE_TRACE_MEMORY` with the message hook): `msg_post_000f`
(`WM_PAINT`) 570, steady 60 a second, while `paints`, `shell_draws`, `shell_processes` and `shell_items`
are 0. Nothing in Verve asks for these frames: no Verve view paints (`paints` 0). The fork's
`WindowsPlatform::begin_vsync_thread` (`crates/gpui_windows/src/platform.rs`) runs a `VSyncProvider`
thread that waits on `DwmFlush` and then calls `RedrawWindow(.., RDW_INVALIDATE)` on every window, every
vsync, for as long as a window exists (its own comment in `events.rs::draw_window` says so). The main
thread then takes a `WM_PAINT`, runs GPUI's `request_frame` callback, which finds nothing dirty and
draws nothing, and validates; both threads cost processor time (the main thread about 47 ms and the
`VSyncProvider` about 30 ms in 10 s, in 15.6 ms ticks). Proposal, for the fork's owner: invalidate a
window only when it wants a frame. The platform window knows when GPUI wants one (a dirty window, an
`on_next_frame` callback, a requested animation frame, an input that was handled, a resize, a
device loss): have `Window` tell the platform window ("a frame is wanted", an `AtomicBool` the vsync
thread swaps to false before it calls `RedrawWindow`), and let the vsync thread sleep on an event
while no window has the flag, as the macOS display link and the Wayland frame callbacks already stop
when nobody asks. A window that is exposed by the system still gets its own `WM_PAINT`. Verve cannot do
this from outside without hiding frames GPUI needs (a subclass that swallows `WM_PAINT` would not
know what GPUI holds dirty).

**Threads.** The census (`thr_*` of `VERVE_TRACE_MEMORY`) of the quick-start page at 10 s counts 119
threads, 103 of them `@nvwgf2umx.dll`, the NVIDIA Direct3D 11 driver's own. Verve's are about 8.
`D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS` (0x8) asks the driver not to start
them. GPUI's `D3D11CreateDevice` is in the fork (`directx_devices.rs`), so the flag is the fork
owner's to try. What it may cost: the driver's own multithreading of the immediate context (command
building and shader compilation off the caller's thread), so draw-heavy frames may take longer on
the OS thread; what it may save: the stack commit and the idle wakes of about 100 threads. Not
done in `gpu_warm.rs`: the warm-up's device is released at start, and the driver's threads of the
device GPUI makes would stay, so the flag there would be expected to change nothing that stays.

`shell_platform` to `shell_running` (160 ms) is `WindowsPlatform::run` in
`crates/gpui_windows/src/platform.rs`: `connect_initially()` calls `attach_gpu()`, which runs
`DirectXDevices::new()` (`directx_devices.rs`: `CreateDXGIFactory2`, `EnumAdapters`,
`D3D11CreateDevice`, which loads the GPU driver), then `DirectWriteTextSystem::handle_gpu_lost`
(`GPUState::new`), then starts the vsync thread, all on the OS thread before `on_finish_launching`.
Verve cannot move that without a change in GPUI. Proposal, for the fork's owner: call
`on_finish_launching()` first and run `attach_gpu()` on the message loop's first turn (or on a
thread, handing the devices over through `directx_devices`), so that the app's start closure does
not wait for the driver; a window opened before the devices exist would have to wait for them
(`generate_creation_info` unwraps `directx_devices`). Verve's own side of it (a warm-up thread that
makes a device early, `crates/verve-gpui/src/gpu_warm.rs`) is the smaller change and is measured
separately.

## P44: the GPUI fork's three changes

The fork is `Quorafind/zed-c` (local clone `E:\verve-src\zed-c`, branch `verve/p44`, from rev `e679b519`; not pushed). Each
change is one commit and was measured on its own, on the central machine (release build, alternated with the previous build).

### Change 1, `db016f3fd7`: invalidate a window on vsync only when a frame is wanted

`begin_vsync_thread` no longer calls `RedrawWindow` on every window at every vsync. A window has a flag that GPUI's frame waker
and `schedule_frame` set (dirty window, `on_next_frame`, animation frames, a throttled frame, the core's re-arm after a frame),
and so do handled input, resize, DPI and display changes, showing or restoring a window, device recovery, and an active Direct
Manipulation gesture. The thread blocks on a condition variable while no window has the flag and runs one `DwmFlush` at a time
while one has; the device-loss check runs on every tick and after every draw. The core `gpui` crate already had the hooks
(`frame_waker`, `schedule_frame`); only `gpui_windows` changed.

| Measure | Plan build | Change 1 |
|---|---|---|
| Idle CPU (`idle-cpu.ps1`, warm, two alternated rounds) | 63 / 141 ms and 47 / 63 ms (median / best) | **0 ms**, median and best, both rounds (Electron 0) |
| `msg_post_000f` (`WM_PAINT`), 3 to 13 s after the first frame | 570 | **0** |
| `cpu_ms_main`, `cpu_ms_VSyncProvider` | 47 and 30 ms in 10 s | 0, 0 |
| Scroll, list2000 | 60 fps | 60 fps, 0 dropped, p95 21.0 ms; the glides run to the end |
| `first_present` | 301 to 320 ms | 309 ms |

What is left in the idle window: `WM_SYSTIMER` 9, the menu, icon and UAH messages (29 sent), the isolates' 500 ms beat (about
6 ms), and 15 ms in the NVIDIA driver's threads. The tests pass: `verve-gpui --features jit`, `verve-electron`, `real_frames`.

### Change 2, `44f581afcd`: `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS`

| Measure (idle trace about 13 s after the start) | Change 1 | Change 1 + 2 |
|---|---|---|
| Driver threads (`nvwgf2umx.dll`) | 103 | **36** |
| Working set | 76.6 MB | **72.1 MB** |
| Private bytes | 95.9 MB | **89.7 MB** |
| Idle CPU | 0 | 0 |
| Scroll p95, list2000 (two runs) | 20.07 / 19.81 ms | 20.33 / 20.36 ms, 0 dropped in both |
| Warm startup `ready-to-show` | 300 to 309 ms | 300 to 309 ms (same as the plan build) |

The scroll p95 is 0.3 to 0.5 ms worse, inside what two runs separate; no frame was dropped. Kept. A machine with another
driver has another thread count and another cost, so this is the NVIDIA figure.

### Change 3, `b5436ba72f`: the devices off the launch's critical path

`WindowsPlatform::run` no longer builds the DirectX devices before the app's start closure. They are built on a thread
(`DirectXDevices`) started in `run`; the first `open_window` (or a switch to headless) joins it and finishes the attach on the
main thread (DirectWrite's GPU state, the stored devices, the vsync thread).

| Measure | Change 1 + 2 | Change 1 + 2 + 3 |
|---|---|---|
| Bench app `shell_running` | 194 ms | 74 ms |
| Bench app `window_opened` | 226 to 229 ms | 228 to 234 ms |
| Bench app `ready-to-show` | 309 / 309 ms | 307 / 301 ms |
| **Obsidian** (6 runs each, alternated) `first_present` | 1,953 ms | **1,819 ms (-134)**, ranges do not overlap |
| Obsidian `did_finish_load` | 1,912 ms | 1,779 ms |
| Obsidian main script start | 192 ms | 71 ms |

The bench app opens its window at once, so it waits for the device either way and gains nothing; an app that does work before
its first window (Obsidian) gains what that work overlaps. Kept.

**`gpu_warm.rs` stays.** On this build `VERVE_GPU_PREWARM=0` is 10 to 25 ms slower (`ready-to-show` 321 / 323 against 298 / 313):
the warm-up starts earlier than GPUI's thread and GPUI's device finds the driver loaded.

**The price.** A window made before the devices exist waits for them in `open_window`, which blocks the GPUI main thread for
about 150 ms (`create_window` at 76 ms, `window_opened` at 228 to 234). The page is loaded by then, and its frames come from
the shell on that thread and need the window, so its `requestAnimationFrame` starts about 180 ms after its load; Electron
runs it from the load, and Verve before P44 from about 50 ms (`compat.md`, gap 18). Measured in wall-clock time (the startup
test's app with `VERVE_TRACE_STARTUP`, change 2 against change 4, 5 alternated runs, median ms since process creation):

| Build | main script | page load | frames running (3 or more) | after the load | `window_opened` |
|---|---|---|---|---|---|
| Change 1 + 2 | 187 | 193 | 247 | 53 | 219 |
| + changes 3 and 4 | 71 | 86 | 269 | 180 | 218 |

So a hidden window made at `whenReady` starts its page's frames about 22 ms later in wall-clock time than before change 3, and
180 ms after its load instead of 53; the window itself opens at the same time, and the script and the page load 110 to 120 ms
earlier. `real_frames` `windows_that_are_not_drawn_still_run_their_visible_pages_frames` failed
3 of 3 on it (A ran 11 to 13 frames in the 450 ms after its load, the test wants 15), because it makes its windows at
`whenReady`. It now makes them 600 ms later, when the device exists, with every assertion kept; the new test
`a_hidden_window_made_at_ready_starts_its_frames_soon_after_the_load` pins the startup bound (frames running within 500 ms of the
load, then 40 Hz or more). It measured 170 to 186 ms warm, and 314 and 372 ms in two runs right after a fresh test build (cold
driver cache), which is why the bound is 500 ms; it passed 1 of 3 runs at the first bound of 300 ms.

A way to remove it would be an `open_window` that does not block: the renderer, the atlas and DirectWrite's GPU state would
have to exist without a device (`App::open_window` draws at once and inserts glyph tiles into the atlas), and the shell would have
to drive frames for a page whose window does not exist yet. Both sides are large; it was not made.

### Change 4, `3672759c89`: the shaders compiled on the devices thread

Change 2 has a price: without the driver's own threads the driver compiles a shader on the thread that first draws with it, and
at a cold shader cache (the first run of a new install or update) that stalled the GPUI main thread, and every page's frames,
for about 200 ms after the first draw. The thread that makes the devices now also makes GPUI's pipelines and draws one
instance with each into small off-screen targets of the renderer's formats. The shader objects live on the devices
(`SharedShaders`) and the windows' pipelines take those same objects, so what the driver compiled is what they draw with; the
devices made after a device loss get the same warm-up.

Cold first run, the delayed hidden app (frames 450 ms after the load; Electron and the plan build about 20), never-run copies of
each build, three each; second runs are 20 for all:

| Build | First run of a fresh copy | Frames at 100 ms steps (c5) |
|---|---|---|
| Change 1 | 20, 20, 20 | |
| Changes 1, 2 | 14, 14, 11 | `(101,1) (210,1) (319,7)` |
| Changes 1, 2, 3 | 14, 14, 14 | |
| **Changes 1 to 4** | **18, 19, 19** | `(101,1) (202,6) (303,12)` |

A small hitch remains at a cold cache (one or two frames); the warm figure is the same as the others.

| Measure (warm, two alternated rounds) | Changes 1 to 3 | Changes 1 to 4 |
|---|---|---|
| Bench app `first_present` | 293.1 / 296.9 ms | **288.8 / 288.2** |
| Bench app `ready-to-show` | 300 / 295 ms | **291 / 293** |
| Bench app `window_opened` | 218 / 224 ms | 215 / 214 |
| Obsidian (6 runs) `first_present` | 1,805 ms | 1,798 |
| Obsidian `did_finish_load` | 1,773 ms | 1,759 |
| Obsidian main script start | 67 ms | 68 |

`real_frames` on it: the delayed hidden test passes 3 of 3, and the startup-bound test passed 1 of 3 at the 300 ms bound (see
above). Kept.

### Decision

Changes 1, 2, 3 and 4 are kept (fork commits `db016f3fd7`, `44f581afcd`, `b5436ba72f`, `3672759c89`); `gpu_warm.rs` stays; the
experiment of starting the devices thread with the platform (below) is dropped. Pushing the fork waits for the user.

### Dropped: the devices thread from `WindowsPlatform::new` (`ef0bcbadf0`)

Starting the thread at the top of `new` instead of in `run`, to shorten the wait. `real_frames` passed 1 of 3 (13 and 14 frames
against 11 to 13); bench app, two alternated rounds, c3 against c4: `first_present` 303 / 305 against 306 / 312, `ready-to-show`
315 / 305 against 314 / 307, `window_opened` 222 / 222 against 226 / 229; Obsidian `first_present` 1,843 against 1,848,
`did_finish_load` 1,803 against 1,793. No gain, and a process that turns headless built a device it did not need. Kept only on
the fork's side branch `verve/p44-c4-dropped`.

### Not tested

Touchpad Direct Manipulation (two-finger scroll, pinch, and change 1's 2 s grace after a contact starts): the machine has no
touchpad.

## What cannot be made the same on both runtimes

- **Process start.** The first-frame time starts at the script's `Date.now()` before
  `CreateProcess`, which is the same for both, but Electron's `electron.exe` then starts its GPU
  and utility processes while Verve is one process. That is a real difference and is what the
  table measures; it is not removed.
- **First frame.** The first `requestAnimationFrame` callback is what a page can see in both. In
  Chromium it runs before the frame is painted and presented; in Verve it runs when the shell asks
  for the next frame. The two differ by a frame at most, in opposite directions. `first_present`
  (Verve only) is the shell's own mark of the same moment, taken when the frame is drawn.
- **Clocks.** `Date.now()` has a resolution of 1 ms in both, so a single run is good to about
  2 ms.
- **Scroll frames.** The count is of animation-frame callbacks, which a page that is scrolling
  gets on every refresh in both runtimes. Electron's compositor-side frame count and the shell's
  "built" time (Verve, `VERVE_FRAME_STATS`) have no counterpart in the other runtime. The wheel
  reaches Chromium and GPUI by different routes; `-WheelInput sendinput` is the one input path
  that is the operating system's own for both.
- **IPC timing.** `performance.now()` is coarse in Chromium (100 microseconds); the table's
  mean is exact for both.
- **Memory.** Electron's tree has four or more processes with shared pages counted in each
  working set; Verve has one. The table gives private bytes next to the working set for that
  reason; neither is "the" figure.
- **Idle CPU.** A process of Electron's tree that ends during the 10 s is not counted, and one
  that starts is counted from its start; none should either way in an idle window.
- **Cold.** For Electron a new profile is a cold V8 code cache and GPU cache; for Verve it is a
  cold `Code Cache`, which no step has wired yet, so today `cold` and `warm` should differ only by
  what the operating system has cached.

## Other platforms

The apps in `scripts/temporary/electron-bench/apps` are plain Electron JavaScript and run anywhere. The
scripts are Windows PowerShell 5.1 and use Win32 for what Node cannot do. A Linux or macOS port
needs:

- **Launching and the tree.** `spawn` with the same environment and `--user-data-dir`;
  the tree from `pgrep -P` recursively (or `ps -o pid=,ppid=`).
- **Memory.** Linux: `/proc/<pid>/smaps_rollup` (`Rss`, `Private_*`) per process, summed. macOS:
  `ps -o rss=` (resident) and `footprint` or `vmmap -summary` for private.
- **CPU.** Linux `/proc/<pid>/stat` fields 14 and 15; macOS `ps -o time=` (coarse; `proc_pidinfo`
  with `PROC_PIDTASKINFO` is exact).
- **Wheel input.** Linux: `xdotool click 5` on X11 (nothing equivalent is delivered to a Wayland
  window from outside; use a compositor test hook). macOS: `CGEventCreateScrollWheelEvent` posted
  to the window's process with `CGEventPostToPid`, which needs the Accessibility permission.
- **Process start time for the trace.** `trace.rs` reads it on Windows only; Linux would use
  `/proc/self/stat` field 22 with `CLK_TCK` and boot time, macOS `proc_pidinfo`
  (`PROC_PIDTBSDINFO`, `pbi_start_tvsec`). Until then the trace begins at `init`.

## P46: where Obsidian's start-up goes

[P46](packages/P46-obsidian-1s.md) adds two kinds of line to `VERVE_TRACE_STARTUP` (same switch, nothing when it
is off), and `scripts\temporary\electron-bench\obsidian-start.ps1` to measure Obsidian's window and note-open times from
outside, Electron and Verve alternated (`-VerveExe`, `-ElectronDir`; each Verve run's trace lines go to
`$OutDir\obsidian-trace\verve-run<n>.txt`). The numbers are the coordinator's, from a quiet machine; this section
says what the lines mean.

**`verve-trace script`**: one line as each script ends, in the main process and in the renderers.

```
verve-trace script role=renderer-1 kind=classic url=app.js@obsidian.asar bytes=5120000 cache=off compile_us=310000 run_us=900000 self_us=410000 at_us=455000
```

- `role`: `main` or `renderer-<contents id>`. `url`: the file name, and the `.asar` it is in.
- `kind`: `classic` (`<script src>` and inline, run by the document), `cjs` (a `require`d CommonJS file, and the
  main process's entry script), `module` (an ES module's compile only: Boa evaluates a graph in one call, so
  a module has no run of its own) and `module-run` (the evaluation of a `<script type=module>`'s graph, its
  compiles inside).
- `cache`: the code cache for the compile, `hit`, `miss`, `refused` or `off` (no cache set; a classic script
  never has one).
- `compile_us`: parse and compile, or reading the cache entry. For a `cjs` file a `require` that follows the
  loader's early format decision reports the compile it did then.
- `run_us`: the top-level run, with the scripts it `require`s inside it. `self_us`: the same without the
  compiles, file reads, timers, microtasks and listeners that ended inside it (so a script that only
  `require`s many files has a small `self_us`).
- `at_us`: when its own work began (its compile, or its run when the compile was made earlier), since process
  creation, as the `points` line.

**`verve-trace accounts`**: two lines, `stage=dom_content_loaded` (renderer thread, as the event fires) and
`stage=first_present` (the owner's accounts as of its last published view before the shell drew the first
frame). Only the first page to get its document is counted, from `document_fetched`.

```
verve-trace accounts stage=dom_content_loaded at_us=2147000 wall_us=1900000 script=900000/310 compile=310000/420 timers=... micro=... events=... turn=... style_forced=.../n style_frame=... layout_forced=... layout_frame=... ipc=.../n file=.../n idle=... other_us=... file_bytes=... host_calls=... gc_runs=... main_file=n/bytes/us ipc_top=channel:n:total_us:max_us,... file_slow=name:us,...
```

Every `name=<us>/<spans>` is **exclusive**: a span's time leaves out the spans that ended inside it, so
the accounts and `other_us` add up to `wall_us` (since `document_fetched`).

| Account | Includes | Excludes |
|---|---|---|
| `script` | the bodies of classic scripts, `cjs` modules and `<script type=module>` graphs, with the host calls they make | compile, file reads, style, layout, `sendSync`, nested timers and listeners |
| `compile` | parse and compile, or the cache read, of every kind | the classic-script `eval` and `new Function` of a page (Boa's own, not timed) |
| `timers`, `micro`, `events` | the callbacks of timers (and the network poll before them), of microtasks and of event listeners | what ended inside them |
| `turn` | the rest of a thread's turns: parsing HTML, loads, DOM bindings called by the host, publishing a view | the above, and the time before the first turn |
| `style_*` | `Document::absorb`, the cascade and its restyle | the snapshot clone and the layout |
| `layout_*` | the layout provider: the box tree, text shaping, placing, the display list | styles |
| `ipc` | the page's thread held in `ipcRenderer.sendSync`, by channel (`ipc_top`: calls, total and slowest 碌s) | `invoke` and `send`, which do not wait |
| `file` | `fs` reads and `require` reads (in the kernel) and the page's `file:` loads, with their bytes (`file_bytes`) and the three slowest paths | directory and `stat` calls |
| `idle` | the isolate waiting for a job or a timer | |
| `other_us` | the rest of the thread's wall time: between turns, the Hub's hand-off | |

`_forced` is a style or layout that happened while a script, a timer, a microtask or a listener was running (a
script read geometry or style); `_frame` is one the host asked for (`publish`, the observers, input).

Other counts: `host_calls` is the number of `with_dom` calls, the way the page's bindings reach the DOM (a
count, not a time); `gc_runs` is the collections of the page thread's collector since `document_fetched`;
`main_file` is the main process's file reads (`count/bytes/碌s`, inclusive, since the process began, not since
`document_fetched`).

**After `first_present`**: the owner's accounts go on, for 20 s after `document_fetched`, as more `verve-trace accounts`
lines, cumulative since `document_fetched`: `stage=t<seconds>` (once a second) and `stage=title` (each time the
title changes, with ` title=<title>`, spaces as `%20`). They are written by the page's own thread, as the first
span of its accounts to end after each second (`timing::tick_at`), so a job that runs for seconds is written when
its first span ends, and the spans open at that moment (the script that is running) are not in the line yet; a
page that is idle writes at its next job. The `at_us` of a line is when it was written.

More fields on every accounts line:
- `frames=us/n`: `requestAnimationFrame` callbacks (`frames_fired` counts the callbacks, `timers_fired` the timers).
- `style_dirty`, `style_restyled`, `style_full`: the nodes a restyle took as changed and as restyled, and the
  restyles of the whole document. `layout_nodes`, `layout_full`, `shaped_runs`: the boxes laid out, the layouts
  that rebuilt the box tree, and the runs of text shaped. A full relayout for each read shows as `layout_full` near
  `layout_forced`'s count.
- `forced_top=<kind>:<cause>:<n>:<us>,...` (top 8 by own microseconds): the style and layout a script forced, by
  what forced it. A cause is `getComputedStyle`, or the source line of the read in verve-dom (`geometry.rs:70`:
  `client*`, `offset*` and `scroll*`; `rect.rs:58`: `getBoundingClientRect`; `document.rs` for `elementFromPoint`;
  `range_rects.rs`; and so on); `other` has none. Style by `getComputedStyle` is also counted in the `style` accounts,
  as it was not before.
- `gc_runs` stays the collection count: a pause time is not measurable without a hook in Boa.

**Not measured**: the time of a collection (Boa's collector has no hook, and the kernel is all this package may
touch), `eval` and `new Function` per call, per-binding time inside the DOM, and a per-module evaluation time
for ES modules (Boa evaluates the graph in one call: `module-run`).

### Which functions the JavaScript time goes to: `VERVE_JS_PROFILE`

The accounts say how long scripts, microtasks and timers ran; a profile says in which functions.
`VERVE_JS_PROFILE=<dir>` (read once, as the process starts; off when unset, and `VERVE_TRACE_STARTUP` is
independent of it) samples the JavaScript stack of every isolate the process makes — Electron's main process,
each page, `verve run` — 1,000 times a second (`VERVE_JS_PROFILE_HZ` for another rate), and writes two files
per isolate into `<dir>`, named `<role>-<pid>`: `main`, `renderer-<contents id>` (`renderer-1` is the first
window's page; `renderer-1-nav1` the isolate a navigation gave it), `run`. They are written 5, 10 and 20 s after
the isolate started, when it ends and when the process exits, each time replacing the last, so a run that is
killed keeps what the write before had.

To profile Obsidian's start-up, with the same copies as `obsidian-start.ps1` (`$Work\run\Obsidian.exe` is a
release Verve `electron.exe`, `$Work\profile` a profile that script has given `obsidian.json`):

```powershell
cargo build --release -p verve-gpui --bin electron --features jit
Copy-Item target\release\electron.exe E:\verve-test\obsidian\run\Obsidian.exe -Force
$env:VERVE_JS_PROFILE = 'E:\verve-test\p46\js-profile'
Start-Process E:\verve-test\obsidian\run\Obsidian.exe -WorkingDirectory E:\verve-test\obsidian\run `
  -ArgumentList '--user-data-dir="E:\verve-test\obsidian\profile"', '--lang=en-US'
Remove-Item Env:VERVE_JS_PROFILE
# Wait for "Welcome - vault - Obsidian", then close the window (or wait 5 s for the first write).
Get-Content E:\verve-test\p46\js-profile\renderer-1-*.top.txt
```

**`<role>-<pid>.folded`**: one line per stack sampled, the frames outermost first, then the samples it got,
the most sampled first: `(anonymous) (app.js:1:1);t (app.js:1:802113);e (app.js:1:4211) 37`. That is the
folded format flame-graph tools read (`inferno-flamegraph`, `flamegraph.pl`; speedscope opens the file as it
is). A frame is a function: its name (`(anonymous)` for one without, and for a script's top level), the file
name of its script's address or path, and the line and column where its code starts — the column matters,
`app.js` is one line. A native function (a DOM binding, a builtin) is `name (native)`, on top of the frame
that called it. At 1,000 Hz a sample is about a millisecond of that isolate's JavaScript.

**`<role>-<pid>.top.txt`**: a header, `renderer-1-1234: 2961 samples, one every 1000 us, in 5003 ms; 1840 more
asked while no script ran`, then the 40 frames with the most **self** samples (the frame was the one running)
and the 40 with the most **total** samples (it was anywhere on the stack, once per sample however deep it
recursed), each with its count and its share of all the samples.

How a sample is taken, and what that does to the numbers:

- A thread asks each isolate for a sample once a period; Boa takes it at the isolate's next **safe point**: a
  call, a loop's back-edge, or a native function's return, in the interpreter and in JIT-compiled code alike
  (compiled code checks the same flag at its back-edges and before its calls). Each request counts once, so a
  sample taken late counts for every request it answers.
- **A native call** that a request comes in counts for the native, as its own leaf: the time a forced restyle
  or layout takes inside `getBoundingClientRect` or `offsetWidth` shows as that binding, under the JavaScript
  that read it. Time between two safe points that is not in a native counts for the frame that reaches the
  second one (the caller of the next call, the loop going around again); that is the bias, at most the length
  of straight-line code.
- **Not JavaScript**: a request made while no script runs (parsing HTML, a frame's style and layout, IPC,
  idle) is charged to nothing; the header counts them as "asked while no script ran". So is the end of a job
  after its last safe point, a small undercount.
- Not profiled: workers; and a frame is a function, not a line.

Off, the profile costs what the interrupt check cost before it, one relaxed load at each call and back-edge
(the two share one flag word), and one more relaxed load of the same word as each native function returns; no
thread is started and nothing is written.

## Reproducing

From the worktree, with a release `electron.exe` (Verve) and the unpacked Electron 39.8.10, one
script at a time on a quiet machine. The exact order is in the report that came with this phase:
`trace.ps1`, `code-cache.ps1`, `startup.ps1`, `memory.ps1`, `idle-cpu.ps1`, `ipc.ps1`,
`scroll.ps1`, each for Verve and then (but `trace.ps1` and `code-cache.ps1`) for Electron.
