# Compatibility matrix

P41's file. The API-coverage and app tables the package describes are not generated yet; this
file holds the gap list of the first real app, Obsidian, until they are.

## Apps

| Level | App | Version | Status | Blockers | Last run |
|---|---|---|---|---|---|
| L2/L3 | Obsidian (closed source; path C, run by hand on the maintainer's machine, never in CI) | 1.9.14, Electron 37.6.0 | renderer runs and draws Obsidian's loading screen, then stops at gap 7 (milestone A done, B open) | renderer start (milestone B), see the gap list | 2026-11-27 |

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
| 7 | Metadata cache: `new Worker("worker.js", { name })` | `TypeError: Worker: 'worker.js' is not a script here`. The kernel's `Worker` (`src/worker.rs`) takes only `blob:`, `data:` and `file:` scripts and reads them synchronously; a relative URL on an `app://` page has to be resolved against the page and fetched through the page's loader (asynchronously, from the main process's `protocol.handle`). Obsidian shows "An error occurred while loading Obsidian" with its progress bar (`E:erve-test\obsidian\shot-40-0.png`: the app's own HTML/CSS render correctly) | open, blocks milestone B: kernel `Worker` plus verve-dom's `Loader`, about 150-250 lines; plan in the report |

Obsidian's contact with its update server (`github.com/obsidianmd`) is expected and harmless here.
