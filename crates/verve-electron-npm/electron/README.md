# @verve/electron

Verve's `electron`: Electron 39's API on a Rust runtime (Boa + GPUI), in a binary of about 40 MB.

```sh
npm i -D electron@npm:@verve/electron      # the alias; `require('electron')` is Verve's executable
npx electron .
```

- The version is `39.2.0-verve.N`: `39.2.0` is the Electron API it follows, `N` is Verve's build. In an
  electron-builder config write `electronVersion: "39.2.0"`.
- `install.js` downloads nothing: it copies `dist/` out of the platform package npm installed
  (`@verve/electron-<platform>-<arch>`, an optional dependency). Use `npm i --include=optional`
  if it is missing, and `ELECTRON_SKIP_BINARY_DOWNLOAD=1` to skip it.
- Without the alias, set `ELECTRON_MIRROR` / `ELECTRON_CUSTOM_DIR` to Verve's releases, or replace an
  installed app's exe: `docs/electron/replace-installed-app.md` in the repository.

## Packagers (observed 2026-11-27 with electron-builder 26.18.0, @electron/packager 20.3.0, electron-forge 8.0.1)

The `dist/` is laid out like an Electron 39.2.0 release (`electron.exe`, `resources/default_app.asar`, `version`,
`LICENSE`, `LICENSES.chromium.html`, `locales/en-US.pak`; macOS adds `Electron.app` with placeholder helper apps).

```js
// electron-builder (package.json "build"): the dist/ of the installed alias, and the Electron it claims to be
{ "electronDist": "node_modules/electron/dist", "electronVersion": "39.2.0" }

// electron-forge / @electron/packager: a folder holding electron-v39.2.0-verve.N-<platform>-<arch>.zip
packagerConfig: { electronZipDir: path.resolve(__dirname, 'zips') }   // and electronVersion '39.2.0-verve.N'
```

With the official `electron` package and the release as a mirror (path B), set
`ELECTRON_MIRROR=https://github.com/Quorafind/verve/releases/download/` and
`ELECTRON_CUSTOM_DIR=electron-v{{ version }}`, and give electron the version `39.2.0-verve.N`.
`@electron/rebuild` is not supported: native modules are not (P50).
