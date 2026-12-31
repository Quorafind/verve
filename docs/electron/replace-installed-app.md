# Run an installed Electron app with Verve

Test Verve on **a copy of the app** without changing its code or repackaging it.
This is path C in the [distribution guide](packages/P40-npm-dist.md), which
also covers npm aliases and download mirrors.

On Windows, the [PowerShell helper](../../examples/showcase/electron/05-replace-existing-app/README.md)
can copy the app, replace its executable and launch it with a separate
`--user-data-dir`. Use a test workspace or vault for the app's own files.

## Manual setup on Windows

1. Close the app. Back up the entire installation directory, including
   `<App>.exe`, `resources/`, DLLs and PAK files. Work in a separate copy.
2. Replace the copy's `<App>.exe` with Verve's `electron.exe`. Keep the
   original app's filename.
3. Keep `resources/app.asar` and `resources/app.asar.unpacked/` intact.
   You can leave Chromium's `*.dll`, `*.pak`, `icudtl.dat` and
   `snapshot_blob.bin` in place. Verve ignores them.
4. If needed, [restore the icon and version](#restore-the-icon-and-version)
   and review [the executable's fuses](#electron-fuses-and-asar-integrity).
5. Launch the copied `<App>.exe`. For a separate test profile, run
   `<App>.exe --user-data-dir="C:\path\to\test-profile"` in Command Prompt.
   Double-clicking the executable can reuse your usual profile.

### Restore the icon and version

Verve ships with placeholder Electron resources. To replace them, run
`npm i rcedit` in a temporary directory and use the bundled executable.
The npm package `rcedit` 5.0.2 has no `bin` entry. Substitute the paths
to the copied executable and your icon, and set the correct version.

```bat
node_modules\rcedit\bin\rcedit-x64.exe "<App>.exe" --set-icon app.ico --set-version-string ProductName "<App>" --set-version-string FileDescription "<App>" --set-file-version 1.2.3 --set-product-version 1.2.3
```

You can also call the Node.js API from an async function.

```js
await require('rcedit')('<App>.exe', {
  icon: 'app.ico',
  'version-string': { ProductName: '<App>' },
  'file-version': '1.2.3'
})
```

Editing resources with `rcedit` has been tested on Verve. Verify the release
checksum before editing. The edited executable will have a different hash.

## macOS and Linux

On macOS, replace `Contents/MacOS/<App>` with the Verve Mach-O executable
and re-sign the app using its original signing process. The JIT requires
`com.apple.security.cs.allow-jit` in the [entitlements](../../ci/macos/allow-jit.entitlements).

On Linux, replace the `<app>` executable. The Windows tests below did not
cover manual replacement on macOS or Linux.

## Compatibility limits

### Native modules

Verve enables `verve-napi` by default as of Verve `v0.2.0` and
Electron `v39.2.0-verve.2`.

- **Node-API v1–v10.** Prebuilt `.node` modules using `napi-rs`,
  `node-addon-api` or the C Node-API can load without recompilation.
  Verve provides a subset of libuv, including `uv_async`, `uv_queue_work`,
  `uv_mutex` and `uv_thread`.
- **Module location.** Verve loads modules in `app.asar.unpacked/` from
  disk and resolves adjacent libraries there. It extracts single-file
  modules inside `app.asar` to a private temporary directory and cleans
  up on exit.
- **Unsupported dependencies.** Add-ons that link directly against the V8
  or NAN C++ ABI, including builds of `better-sqlite3`, older `node-pty`
  and `robotjs`, or require unsupported libuv features can fail with
  `ERR_DLOPEN_FAILED` at `require()` or `process.dlopen()`. Rebuilding
  alone cannot supply those APIs. Consider a Node-API alternative,
  WebAssembly, JavaScript or a separate process.
- **Crashes.** A native memory fault can terminate the process that loads
  the add-on. This can bring down the entire app in a single-process build
  or when the add-on runs in the main process.

### Electron fuses and ASAR integrity

Fuses live in the executable. Replacing it resets them to Verve's defaults.
Check the original settings before testing. To reapply a fuse, substitute
its name and choose `on` or `off` in
`npx @electron/fuses write --app <App>.exe <name>=on|off`.

If the original app used `EnableEmbeddedAsarIntegrityValidation` with
electron-builder or `@electron/packager`, the Windows executable contains
an `INTEGRITY/ELECTRONASAR` resource. Replacing the executable removes
that record. Verve disables this fuse by default, so the replacement
does not enforce the original integrity check.

To preserve the check, repackage the app with the integrity resource or
copy the original resource with `resedit` for the unchanged archive.
Enabling the fuse without the record makes Verve exit with
`FATAL: FindResource failed.` No command-line option overrides the fuse.

### Chromium-specific behavior

Verve runs without Chromium. See the [compatibility matrix](compat.md)
for observed differences. Test any Chromium-specific `webPreferences`
your app depends on.

## Rollback

Close the test copy and launch the original app. If you replaced files
in the installation directory, restore the full backup from step 1.

## Recorded Windows tests

- **2026-11-27.** A win32 app packaged with `@electron/packager` 20.3.0
  started and exited normally after replacement with a Verve build that
  lacked Windows resources. This run did not cover the P41 L1
  electron-builder installer example on the P40 manual checklist.
- **December 2026.** The `v39.2.0-verve.1`–`v39.2.0-verve.3` series
  included Windows icon and version resources, JIT v2 and N-API v10 exports.
  An in-place test with Obsidian 1.9.14 on Windows 10 x64 recorded
  561 ms startup and 249.6 MiB idle memory.
