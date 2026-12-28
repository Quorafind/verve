# Security Policy

## Security Model

Verve is designed around explicit capability boundaries:

- **`verve run` permission sandbox**: Filesystem reads/writes, network connections/listeners, workers, and child processes are denied by default (`ERR_ACCESS_DENIED`) unless explicitly granted. Paths are canonicalized before validation so `..` segments and symlinks cannot escape granted directories.
- **Electron renderer isolation**: Renderers without `nodeIntegration` have no Node globals, no filesystem grants, and confined worker realms; `contextIsolation` isolates preload and page worlds in separate Boa realms.
- **ASAR integrity & fuses**: When `EnableEmbeddedAsarIntegrityValidation` is enabled via `@electron/fuses`, Verve validates both archive header SHA-256 against the executable's integrity resource and per-block file digests.
- **Bytecode code cache**: Cache entries are HMAC-SHA256 authenticated with a per-user secret stored outside the cache directory.
- **`verve install`**: Never executes package lifecycle scripts (`preinstall`/`install`/`postinstall`) and verifies tarball SHA-512 integrity prior to extraction.

## Reporting a Vulnerability

If you discover a security vulnerability (such as a sandbox escape, ASAR integrity bypass, JIT memory safety bug, or code cache forgery), please **do not** open a public issue.

Instead, please use GitHub's **Private Vulnerability Reporting** ("Report a vulnerability" in the repository's **Security** tab) with:

1. Affected component (`verve` CLI, `electron`, `verve-asar`, `verve-dom`, or `crates/boa/`).
2. Minimal reproduction script or steps.
3. Platform, architecture, and commit / release version.

We will acknowledge reports promptly and coordinate a fix before public disclosure.
