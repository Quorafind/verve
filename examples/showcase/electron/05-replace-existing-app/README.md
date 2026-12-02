# Try Verve on an Existing Electron App (Zero-Risk Copy)

This helper lets you test Verve on any installed Electron desktop app (such as Obsidian or your own app) **without touching your original installation or user profile**.

> **Note:** No proprietary `.asar` files are bundled here. You supply your own locally installed app directory.

## Quick Usage (Windows PowerShell)

```powershell
# Minimal mode copies only resources/ + Verve's electron.exe (no Chromium DLL/PAK bloat)
.\try-on-installed-app.ps1 `
  -AppDir "C:\Path\To\YourApp" `
  -AppExe "YourApp.exe" `
  -VerveExe "..\..\path\to\electron.exe" `
  -WorkDir ".\sandbox-run" `
  -Minimal `
  -Launch
```

## What It Does

1. Copies `resources/` (containing `app.asar` and `app.asar.unpacked/`) into a fresh sandbox folder.
2. Places Verve's `electron.exe` alongside it under the original `<App>.exe` name.
3. Launches with a fresh `--user-data-dir` so your personal data and settings are never touched.
4. Prints the before/after total footprint on disk.

For full manual replacement, `rcedit` icon restoration, and Electron fuse notes, see [`docs/electron/replace-installed-app.md`](../../../../docs/electron/replace-installed-app.md).
