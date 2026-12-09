# Verve CLI — Lightweight Node.js & TypeScript Runtime

`verve` is a standalone, single-binary Rust JavaScript/TypeScript runtime targeting **Node 22 + Web API compatibility** with a **Deno/Node-compatible permission sandbox**, zero-config TypeScript execution, a built-in package installer, and persistent bytecode caching.

---

## Commands

```sh
# Execute a JS or TS entry file (`run` is optional)
verve run [flags] <entry.js|.mjs|.cjs|.ts|.mts|.cts> [args...]
verve [flags] <entry.js|.mjs|.cjs|.ts|.mts|.cts> [args...]

# Evaluate inline code (like `node -e` / `node -p`)
verve run [flags] -e "<source>" [args...]
verve run [flags] -p "<source>" [args...]

# Install dependencies from package.json without Node or npm
verve install [flags] [dir]

# Print version / help
verve --version
verve --help
```

> **Drop-in `ELECTRON_RUN_AS_NODE=1` mode**: Verve's `electron` binary also honors `ELECTRON_RUN_AS_NODE=1` (when the `RunAsNode` Electron fuse is enabled), running with Node's exact flag rules and unconstrained permissions unless `--permission` is passed.

---

## Native TypeScript Support

Verve natively runs `.ts`, `.mts`, and `.cts` files with zero build step (powered by `oxc`):

- **Type stripping first**: Erases type annotations in place so every line and column matches the original source.
- **Automatic transform fallback**: Syntax that requires code generation (`enum`, `namespace`, parameter properties) is transparently transformed without failing.
- **Module interop**: `.mts` loads as ESM, `.cts` loads as CommonJS, and `.ts` respects the nearest `package.json`'s `"type"` field (or detects syntax automatically).
- `node:module`'s `stripTypeScriptTypes(code, { mode: 'strip' | 'transform', sourceMap, sourceUrl })` and `registerHooks` are also available for custom loaders.

```sh
verve run --allow-read=. app.ts
```

---

## Built-in Package Installer (`verve install`)

`verve install` (alias `verve i`) resolves and installs `package.json` dependencies directly into `node_modules` and writes a standard `package-lock.json` (lockfile v3) — **requiring neither Node nor npm**:

```sh
verve install                     # Install dependencies + devDependencies
verve install --omit=dev          # Production dependencies only
verve install --offline           # Use lockfile + local tarball cache only
verve install --registry=<url>    # Override registry (also reads NPM_CONFIG_REGISTRY)
verve install --no-lockfile       # Skip reading/writing package-lock.json
verve install --use-env-proxy     # Route through HTTP_PROXY / HTTPS_PROXY
```

By design, `verve install` **never executes untrusted lifecycle scripts** (`preinstall` / `install` / `postinstall`), and verifies `dist.integrity` (SHA-512) before unpacking every tarball.

---

## Permission Sandbox

By default, `verve run` enforces zero-trust permissions (like Deno and `node --permission`). The entry script itself is readable; everything else requires an explicit flag (otherwise throwing Node's `ERR_ACCESS_DENIED`):

| Capability | Deno-style flag | Node-style flag |
|---|---|---|
| Grant everything | `-A`, `--allow-all` | — |
| Read files | `--allow-read[=a,b]` | `--allow-fs-read=<path>` (repeatable, `*` for all) |
| Write files | `--allow-write[=a,b]` | `--allow-fs-write=<path>` (repeatable, `*` for all) |
| Network (outbound + listen + DNS) | `--allow-net[=host[:port],...]` | — |
| Web / Node workers | `--allow-worker` | — |
| Spawn child processes | `--allow-run` | `--allow-child-process` |

Paths are canonicalized (resolving `..` and symlinks) before checking grants. Scripts can inspect capabilities via `process.permission.has(scope, reference)`. A child process that is this very executable (`spawn(process.execPath, ...)`) is started with the same permission flags as its parent, with paths made absolute, so it is never more permitted than its parent.

---

## Performance & Runtime Flags

| Flag / Env | Description |
|---|---|
| `--code-cache=<dir>` / `VERVE_CODE_CACHE=<dir>` | Override the user-signed persistent bytecode cache folder |
| `--no-code-cache` / `VERVE_CODE_CACHE=0` | Disable the default bytecode cache |
| `--jitless` / `VERVE_JIT=0` | Disable Cranelift JIT (run purely interpreted) |
| `--use-env-proxy` / `NODE_USE_ENV_PROXY=1` | Route `fetch`, `WebSocket`, and `http`/`https` through `HTTP_PROXY` / `HTTPS_PROXY` (respecting `NO_PROXY`) |
| `--disable-proto=throw\|delete` | Harden `Object.prototype.__proto__` (same as Node) |
| `--stack-size=<KiB>` | Configure the script thread stack size (minimum 4 MiB, default 64 MiB) |
| `--no-warnings` | Silence `process.emitWarning` |
| `VERVE_JS_PROFILE=<dir>` | Sample JS call stacks (default 1,000 Hz) and write `.folded` flame-graph files + `.top.txt` summaries |

---

## Supported Node 22 & Web APIs (All Native Rust)

- **Modules**: CommonJS (`require`, `require.resolve`, `require.cache`) + native ESM (`import`, `import()`, `import.meta.{url,filename,dirname,resolve}`, `with { type: 'json' }`, `data:`/`blob:` modules, package `exports`/`imports`, synchronous `require(esm)`).
- **Networking**: `fetch` (streaming body, `gzip`/`deflate`/`br`, redirects, `AbortSignal`), `WebSocket` (`ws`/`wss`), `node:http`, `node:https`, `node:net`, `node:tls` (rustls + native root certs), `node:dgram` (UDP), `node:dns` (`lookup` + record queries).
- **I/O & Data**: `node:fs` (sync, callback, promises, streams, `FileHandle`, `Dir`, `watch`), `node:path` (`posix`/`win32`), `node:stream` (`Readable`/`Writable`/`Duplex`/`Transform`/`pipeline`/`finished`, `stream/promises`, `stream/web`), `node:buffer`, `node:zlib` (`gzip`/`deflate`/`brotli`/`crc32`), `node:string_decoder`, `node:readline`, `node:os`.
- **Crypto & Encoding**: `node:crypto` + `crypto.subtle` (SHA/MD5, HMAC, PBKDF2, HKDF, scrypt, AES-GCM/CBC/CTR/ECB/KW, RSA generate/PKCS#1 v1.5/PSS/OAEP, ECDSA & ECDH P-256/P-384, Ed25519, X25519, X.509 public-key extraction, `KeyObject`, `randomBytes`/`randomUUID`/`timingSafeEqual`), `TextEncoder`/`TextDecoder`, `atob`/`btoa`, `structuredClone`.
- **Concurrency & Diagnostics**: `node:child_process` (`spawn`/`exec`/`execFile`/`fork` + `*Sync` + IPC), `node:worker_threads`, Web `Worker`, `MessageChannel`/`BroadcastChannel`, `node:vm`, `node:async_hooks` (`AsyncLocalStorage`), `node:perf_hooks`, `node:util`, `node:assert`, `node:events`, `node:timers`, `node:url`, `node:querystring`.
- **Web Platform**: `Headers`/`Request`/`Response`/`FormData`, `Blob`/`File`, `URL`/`URLSearchParams`/`URLPattern`, `EventTarget`/`AbortController`, `WebAssembly` (wasmi), `Intl` (`Segmenter`, `DateTimeFormat`, `NumberFormat`, `Collator`, `PluralRules`, `RelativeTimeFormat`, `ListFormat`, `DisplayNames`, `Locale`), `indexedDB`.
