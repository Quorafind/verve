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
