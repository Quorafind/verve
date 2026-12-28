# Verve Showcase & Self-Test Packs

[中文说明](README.zh-CN.md)

Explore **Verve Browser**, **Verve Electron**, and the **Verve CLI** with interactive examples and automated checks.

Every scenario has **zero external npm dependencies** and can be tested in seconds.

---

## 1. Verve Browser (`browser/`)

Each example is one self-contained HTML file with no external requests. Run these commands from `examples/showcase/` or the unpacked showcase directory.

- [Fern Valley](browser/01-trail-guide/index.html) · Switch trails, then step through a fictional hiking route. The SVG path, waypoint marker, walking time, and field notes update together.
- [Pixel loom](browser/02-pixel-loom/index.html) · Choose a thread and tap the Canvas grid. Toggle mirror mode, undo a pair of stitches or reset the pattern. With the grid focused, use the arrow keys and Space.

To explore in Verve, serve only the example directory on the loopback interface. The browser sandbox blocks direct `file://` navigation.

```sh
python -m http.server 8765 --bind 127.0.0.1 --directory browser
# In another terminal with verve-browser on PATH
verve-browser http://127.0.0.1:8765/01-trail-guide/
verve-browser http://127.0.0.1:8765/02-pixel-loom/
```

The automated run needs no server. It passes both documents to `verve-browser --check` as data URLs and checks route changes, marker positions and pixel values after editing and undoing.

```sh
node browser/run-all.mjs verve-browser
```

Replace `verve-browser` with the path to your browser executable if needed. The remaining sections use the directory names in the built packs.

---

## 2. Electron Replacement Scenarios (`electron-asar/`)

Launch any `.asar` package directly with Verve's `electron` binary — or simply drag and drop a `.asar` file onto `electron.exe` (or its welcome window):

```sh
./electron electron-asar/01-quick-start.asar
./electron electron-asar/02-spa-dashboard.asar
./electron electron-asar/03-list2000-scroll.asar
./electron electron-asar/04-cjk-markdown-files.asar
./electron electron-asar/06-browser-components.asar
```

| Scenario | What it tests |
|---|---|
| `01-quick-start.asar` | `BrowserWindow`, `contextIsolation` + `preload` + `contextBridge`, `process.versions`, and a live 500-call `ipcRenderer.invoke` latency benchmark |
| `02-spa-dashboard.asar` | Interactive SPA workspace: dark/light CSS custom-property theme switching, instant search filtering, batch DOM updates (100+ items), and layout timing |
| `03-list2000-scroll.asar` | 2,000-row DOM layout and smooth 60 fps scrolling with live FPS / `scrollHeight` HUD |
| `04-cjk-markdown-files.asar` | Chinese / Japanese / Korean / Emoji typography, inline SVG icons, live Markdown preview, native `dialog` open/save, and non-blocking `fs.promises` I/O |
| `06-browser-components.asar` | Verve Coastal Studies. With `browser-components` enabled, move panels between sidebars, switch top tabs and hide individual buttons. Standard Electron and builds without the feature open the offline gallery. |
| `replace-installed-app/` | Zero-risk PowerShell helper to test Verve on a sandboxed **copy** of any installed Electron app (e.g., Obsidian) without touching your original installation or profile |

### Automated Verification

```sh
node electron-asar/run-all.mjs ./path/to/electron.exe
```

You can pass either Verve's `electron.exe` or standard Electron's `electron.exe` to compare wall-clock startup time side by side.

---

## 3. Node.js Replacement Scenarios (`node-scenarios/`)

Run individual scripts or the entire verification suite with `verve`:

```sh
# Run all Node.js-replacement self-tests at once
verve run -A node-scenarios/run-all.mjs ./path/to/verve

# Or run each scenario individually:
verve run --allow-net node-scenarios/01-http-api-server/server.mjs
verve run --allow-read=node-scenarios/02-typescript-esm-cjs node-scenarios/02-typescript-esm-cjs/main.ts
verve run --allow-read --allow-write node-scenarios/03-stream-crypto-zlib/pipeline.mjs
verve run node-scenarios/04-sandbox-permissions/sandbox-demo.mjs
verve run --allow-read=node-scenarios/04-sandbox-permissions node-scenarios/04-sandbox-permissions/sandbox-demo.mjs --expect-granted

# Compare Verve vs your local Node.js installation
verve run -A node-scenarios/05-bench-vs-node/compare.mjs --verve ./path/to/verve --node node
```

| Scenario | What it tests |
|---|---|
| `01-http-api-server` | Native `node:http` REST server (`/health`, `/echo`, chunked `/stream`) + built-in `fetch` client (pass `--serve` to keep listening) |
| `02-typescript-esm-cjs` | Zero-config `.ts` execution (`oxc` type stripping + `enum`/parameter-property transform) + ESM `.mts` and CJS `.cts` interop |
| `03-stream-crypto-zlib` | `node:stream/promises` pipeline (`fs` + `zlib` gzip/brotli) + `node:crypto` SHA-256 and AES-256-GCM verification |
| `04-sandbox-permissions` | Default zero-trust sandbox (`ERR_ACCESS_DENIED`) vs explicit `--allow-read` permission grant |
| `05-bench-vs-node` | Side-by-side comparison of cold startup, JSON/regex/Map, native crypto+zlib, and RSS memory against your local `node` |

---

## Building the Packs From Source

From the repository root:

```sh
node examples/showcase/build-packs.mjs --out dist-showcase
# or using Verve itself:
verve run -A examples/showcase/build-packs.mjs --out dist-showcase
```
