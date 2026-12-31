# Chrome extension support in Verve

Use [`--load-extension`](browser-start.md#extensions) to load a compatible
Manifest V2 (MV2) or Manifest V3 (MV3) extension. The
[`verve-extensions`](../crates/verve-extensions/) runtime has no GUI dependency.
[`verve-browser`](../crates/verve-browser/) hosts the runtime and brokers access
to browser services. [`verve-sandbox`](../crates/verve-sandbox/) applies OS
policies to child processes.

## Compatibility

Verve accepts unpacked directories, ZIP archives (including a single enclosing
directory), and CRX2 or CRX3 packages. Extraction checks paths for traversal.
Extension IDs consist of 32 letters from `a` through `p`.

- **MV3** supports service workers with ES modules (`"type": "module"`) and
  relative `fetch()` URLs, `action`, `scripting`, `host_permissions`,
  `web_accessible_resources`, `content_security_policy`, `options_ui`, and
  `sandbox.pages`. The `declarative_net_request` implementation loads static
  rulesets on demand, indexes domains and initiators, and supports query
  parameter removal through `UrlTransform`.
- **MV2** supports common manifest fields, including `background.page` with a
  DOM and a virtual file system (VFS) loader.

The runtime exposes a `globalThis.browser` alias, `chrome.runtime.lastError`,
and callback and Promise forms for MV3 APIs. Coverage varies by method.

| Area | Chrome API namespaces |
| --- | --- |
| Messaging and permissions | `runtime`, `extension`, `permissions`, `privacy` |
| Browser UI | `tabs`, `windows`, `action`, `browserAction`, `pageAction`, `contextMenus`, `commands` |
| Pages and requests | `scripting`, `webNavigation`, `declarativeNetRequest`, `webRequest`, `cookies` |
| Data and utilities | `storage` (`local`, `sync`, `session`, `managed`, `getKeys`, and an IPC proxy), `alarms`, `i18n` |

## Process and execution boundaries

### OS sandbox

Web renderers (`verve-page`, `--verve-renderer`), extension workers
(`--verve-extension`), and Electron renderers use the `OsSandbox` trait.
Their [sandbox profiles](../crates/verve-sandbox/src/lib.rs) are
`PageRenderer`, `ExtensionWorker`, and `ElectronRenderer`, respectively.
The parent retains the `ChildSandboxGuard` for the child's lifetime.
A web renderer exits if sandbox initialization returns an error.

- **macOS** uses Seatbelt (`sandbox_init` and `sandbox_free_error`) with an
  SBPL policy. The `mach-lookup` allowlist depends on the role.
  `allow_system_fonts` enables font and display services. The sandbox also
  sets `RLIMIT_CORE=0`, limits `RLIMIT_NOFILE`, and removes selected `DYLD_*`,
  `LD_*`, and `NODE_OPTIONS` environment variables. A non-strict policy can
  accept an existing Seatbelt sandbox when nesting is unavailable.
- **Linux** uses `PR_SET_NO_NEW_PRIVS`, `PR_SET_DUMPABLE=0`, and `setrlimit`.
  Landlock restricts filesystem access to system resources and paths allowed
  by policy. Non-strict policies can proceed on kernels without Landlock.
  A seccomp BPF filter blocks calls including `ptrace`, `mount`, `execve`,
  `bpf`, `unshare`, and `io_uring_*`. The filter can block `AF_UNIX` sockets
  and returns `EPERM` for `AF_INET` and `AF_INET6` sockets when the policy
  denies outbound networking.
- **Windows** uses Job Objects for pool and per-process memory limits,
  active process limits, and desktop and clipboard restrictions
  (`JOBOBJECT_BASIC_UI_RESTRICTIONS`). The extension worker profile enables
  `KILL_ON_JOB_CLOSE`. The child lowers its token to Low Integrity
  (`S-1-16-4096`) and disables privileges at startup.
  `create_restricted_low_integrity_token` also supports launching with a
  restricted token.

### Workers, extension pages, and content scripts

With `renderer-process` enabled, Verve runs each extension's MV3 service
worker or MV2 background context in a separate sandboxed process
(`--verve-extension --ext-id=<id>`). This isolates worker crashes, memory
limit failures, and watchdog timeouts. The browser's `ExtensionManager`
retains control of permissions, disk storage, VFS checks, tabs, cookies,
and declarative net request (DNR) rules.

Top-level `chrome-extension://<id>/...` pages such as popups and options
pages run in restricted renderers. A `RemoteVfsClient` loads resources for
one extension ID. The host authorizes `RendererToHost::PrivilegedRpc` calls
to `ExtensionHost` (`tabs`, `scripting`, `cookies`, `action`, `contextMenus`,
and `alarms`) and `DnrEngine`. Pages listed in `sandbox.pages` can read their
extension's resources but cannot make privileged calls. Ordinary web
renderers cannot use either `PrivilegedRpc` or `VfsRead`.

`ContentScriptHost` uses `verve_dom::create_world` to give each extension
on a page its own `WorldId`, JavaScript prototypes, and DOM wrappers.
These worlds use `ModuleRules::Web` and have no Node globals. For the
initial URL, matching `ContentScriptBundle` entries arrive with
`ToPage::Start` before HTML parsing so scripts can run at `document_start`.
The renderer provides localized `i18n` messages and a bidirectional
`ContentIpcClient`.

### Permissions and navigation

`CapabilityGate` denies access by default. It checks API and host permissions,
`activeTab`, `web_accessible_resources`, and `externally_connectable`. It
filters sensitive tab metadata and blocks internal schemes such as
`verve://` and `chrome://`. The read-only `ExtensionVfs` rejects `..`,
backslashes, NUL bytes, drive prefixes, percent-encoded traversal, and
symlinks that lead outside the extension root.

The host tracks permissions for each `(tab_id, generation)` pair.

1. The network gateway records main-frame requests and redirect targets,
   including HTTP 3xx responses and redirects from request interception.
2. The host disconnects a renderer if `TabEvent::Committed` names a URL it
   did not observe. A `TabEvent::InPageUrl` must share the committed
   document's origin.
3. When a redirect commits, the host replaces `allowed_extensions` with the
   IDs that match the new URL. This revokes grants specific to the previous
   site. The host fills in `MessageSender.tab`, `url`, and `origin` using
   the verified navigation state.

### Network interception and IPC limits

The host runs [request interception](../crates/verve-browser/src/net/renderer/intercept.rs)
and the [network server](../crates/verve-browser/src/net/renderer/server.rs).
It applies `Protection` filters and serves read-only `web_accessible_resources`
after checking access through `CapabilityGate`.

- `chrome.declarativeNetRequest` supports `Block`, `Allow`, `Redirect`
  (a synthetic HTTP 307), and `ModifyHeaders` for requests and responses.
  The gateway filters unsafe hop-by-hop headers.
- `chrome.webRequest` supports `onBeforeRequest`, `onBeforeSendHeaders`, and
  `onHeadersReceived`. If a handler redirects or cancels a response at the
  headers stage, the host removes the pending request, cancels the upstream
  `NetService` operation, and sends `Response::End` to stop body delivery.

Extension IPC payloads are limited to 4 MiB (`MAX_EXTENSION_IPC_BYTES`).
`wire::BoundedExtBytes` checks the length before allocation. The host limits
concurrent calls to 64 (`MAX_INFLIGHT_EXTENSION_CALLS`).

Each `TabSession` registers tab metadata, a `TabExtensionDispatch`, and a
`TabPushSink` even when no extensions are installed. This lets extensions
use `chrome.tabs.*`, `chrome.scripting.*`, and `Port` messaging with tabs
that were already open at installation. Closing the session removes the
registrations.

## Verification

Both unmodified packages below started without errors in the recorded runs.

| Package | Observed behavior |
| --- | --- |
| uBlock Origin Lite, MV3 `2026.1228.1533` (ZIP) | 20,198 active DNR rules, ad replacement redirects, `fbclid` removal, `popupPanelData` messaging, and injection of four sets of dynamic content scripts |
| uBlock Origin, MV2 `1.78.2` (ZIP and CRX) | Registered `µBlock`, `vAPI`, and `webRequest.onBeforeRequest` |

To repeat the [package smoke tests](../crates/verve-extensions/tests/ublock_compat.rs),
set `VERVE_UBLOCK_DIR` to a directory containing `uBOLite.chromium.zip`,
`uBlock0.chromium.zip`, or `uBlock0.chromium.crx`. The tests skip missing
packages. Run the following checks from the repository root.

```sh
cargo test --offline -p verve-sandbox
cargo test --offline -p verve-extensions
cargo test --offline -p verve-page --features renderer-process memory::tests
cargo clippy --offline -p verve-sandbox -p verve-extensions --all-targets --no-deps -- -D warnings
cargo check --offline -p verve-browser --no-default-features --features rune,web,devtools,renderer-process --lib --bin verve-browser-rune
```
