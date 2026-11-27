# Compatibility matrix

P41's file. The API-coverage and app tables the package describes are not generated yet; this
file holds the gap list of the first real app, Obsidian, until they are.

## Apps

| Level | App | Version | Status | Blockers | Last run |
|---|---|---|---|---|---|
| L2/L3 | Obsidian (closed source; path C, run by hand on the maintainer's machine, never in CI) | 1.9.14, Electron 37.6.0 | renderer runs and stops at "Loading cache..." (gap 8); milestone A done, B open | renderer start (milestone B), see the gap list | 2026-11-27 |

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
| 8 | After the worker starts | Obsidian stays on its loading screen with the text "Loading cache..." (`E:erve-test\obsidian\shot-45-1.png`); `worker.js` is fetched (protocol call #16, 200) and nothing is logged, no error | open, next step: find what the page or the worker waits for (the worker's `onmessage` protocol, the page's IndexedDB cache open, or a missing event) |

Obsidian's contact with its update server (`github.com/obsidianmd`) is expected and harmless here.
