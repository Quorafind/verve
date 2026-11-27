# Compatibility matrix

P41's file. The API-coverage and app tables the package describes are not generated yet; this
file holds the gap list of the first real app, Obsidian, until they are.

## Apps

| Level | App | Version | Status | Blockers | Last run |
|---|---|---|---|---|---|
| L2/L3 | Obsidian (closed source; path C, run by hand on the maintainer's machine, never in CI) | 1.9.14, Electron 37.6.0 | workspace shows with a page-side `offsetParent` stand-in (gap 9, P36); milestone B open until that lands | renderer start (milestone B), see the gap list | 2026-11-27 |

How it is run: `E:\verve-test\obsidian\run-obsidian.ps1 -VerveExe <electron.exe> -Seconds 40` (Windows PowerShell 5.1).
It copies the exe to `run\Obsidian.exe` beside a copy of Obsidian's `resources\`, uses a scratch profile
and a scratch vault, and takes window screenshots through posted messages only. None of Obsidian's code
is in the repository: each gap below has a from-scratch test.

## Obsidian gap list

| # | Step | Failure and cause | State |
|---|---|---|---|
| 1 | `app.asar/main.js` requires `@electron/remote/main` | `Error: No such binding: electron_common_v8_util`: `process._linkedBinding` threw for every name. Electron 39.8.10 links `electron_common_v8_util` and `electron_common_features` in the main process and in a renderer with Node | fixed: `feat(electron): Link the v8_util and features bindings for process._linkedBinding`, contract row in P10 |
| 2 | `obsidian.asar` main: `session.webRequest.onBeforeRequest({ urls: ['app://…/*/*'] })` | `Invalid url pattern app://*/*: Wrong scheme type.`, an unhandled rejection that stopped the window from being made. Electron accepts a custom scheme registered as `standard` | fixed: `fix(electron): Accept standard custom schemes in webRequest filter patterns` |
| 3 | Updater: `downloadUpdate` verifies the downloaded asar | `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM: Public-key cryptography (RSA, elliptic curves, Diffie-Hellman) is not available in this runtime`. Obsidian logs `Failed to perform update` and stays on 1.9.14 | open, the kernel's `crypto` (RSA verify); not blocking; the scratch profile's downloaded `obsidian-*.asar` must be deleted before each run once it works |
| 4 | Native modules (`btime` `binding.node`, fonts) | no error was seen at start-up; not yet exercised | to check at milestone B (P50 owns real loading) |
| 5 | Renderer: `window.require('@electron/remote')` from `app://obsidian.md/app.js` | `Cannot find module '@electron/remote'`: Verve resolved a non-`file:` page's `require` from the working directory. Electron 39.8.10 resolves it from the app's folder (`module.paths` starts at the app's `node_modules`, whatever the cwd) | fixed: `fix(electron): Resolve a non-file page's require from the app's folder` |
| 6 | `remote.getCurrentWindow()` | `webContents.getOwnerBrowserWindow` was missing (`not a callable function` in `@electron/remote/main/server.js:423`) | fixed: `feat(electron): Add webContents.getOwnerBrowserWindow` |
| 7 | Metadata cache: `new Worker("worker.js", { name })` | `TypeError: Worker: 'worker.js' is not a script here`: the kernel's `Worker` took only `blob:`, `data:` and `file:` scripts, read synchronously | fixed: `docs(electron): Add the worker_source kernel hook to P03 and P20`, `feat(kernel): Fetch a worker's script from the host's own addresses`, `feat(dom): Fetch worker scripts through the page's loader`. Module workers (`{type:'module'}`) are not needed by Obsidian: a follow-up |
| 8 | After the worker starts: the loading screen stayed at "Loading cache..." | Not a hang of the cache, the worker or IndexedDB (all three checked with from-scratch pages and instrumented runs). The page went on into `workspace.loadLayout()`, where Obsidian reads `clientWidth`, `scrollLeft` and the like after nearly every DOM change, and each read cost seconds: the cascade copied and re-resolved all of the 914 inherited custom properties of `app.css` for every node several times over, and the dev build ran verve-dom unoptimised. Per read after a one-row change (900 custom properties, 840 nodes): 5.1 s before, 1.8 s after the two cascade commits at opt-level 0, 1.0 s with the dev profile line; `loadLayout` took 18.5 s of page time and takes 7.0 s | fixed (partly): `perf(dom): Skip variable resolution for a node that declares none`, `perf(dom): Share a node's style with its children in the cascade walk`, `perf(dom): Build verve-dom and verve-layout optimised in the dev profile`. What is left is one copy of every inherited custom property per node (the `Style` map holds them) and a by-value comparison of old and new styles in `Document::absorb`: removing it needs custom properties held apart or shared in `Style` (a type change), and restyling less than the changed node's parent is P33 |
| 9 | After `loadLayout` | The main thread never returned: Obsidian walks `el.offsetParent` up to the root, and Verve answers `body` for every connected element, `body` included, so the walk never ends (the heartbeat timer stops, CPU at one core, memory grows). Electron answers `null` for `body` and `html` (and for an element with no box or `position: fixed`) | open, P36 (its branch `electron/p36` replaces this accessor with the layout provider's answer); a page-side stand-in that returns `null` for `body`/`html` shows the vault's workspace (milestone B) |
| 10 | Globals | `IDBFactory` and `IDBVersionChangeEvent` are `undefined` (`indexedDB` itself, `IDBDatabase`, `IDBRequest`, `IDBKeyRange` and the rest exist and work). Obsidian does not use them | open, the runtime's `src/indexeddb.rs`, small, not blocking |

Obsidian's contact with its update server (`github.com/obsidianmd`) is expected and harmless here.
