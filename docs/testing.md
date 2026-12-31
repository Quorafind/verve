# Testing Verve

Choose the smallest suite that covers your change. Tests are grouped by module,
then by feature. Do not run `cargo test --workspace` for routine local checks.

## 1. Run tests

From the repository root, use [PowerShell](../scripts/test.ps1) on Windows or
[Bash](../scripts/test.sh) on Linux, macOS, or Git Bash. Both scripts accept the
same selectors. Replace `scripts/test.ps1` with `bash scripts/test.sh` in the
examples below.

```powershell
# List all 18 modules, their features, and source paths.
scripts/test.ps1 list
bash scripts/test.sh list

# Run one feature or a single optimizing JIT test module.
scripts/test.ps1 net http1
scripts/test.ps1 boa jit-t2:arith

# Run the default suites for a module.
scripts/test.ps1 layout

# Preview tests for changed files, then run against an explicit base.
scripts/test.ps1 changed --dry-run
scripts/test.ps1 changed main

# Forward arguments to the Rust test harness.
scripts/test.ps1 net http1 -- --nocapture
scripts/test.ps1 boa jit-t2:deopt -- --nocapture
```

`changed` combines the paths in `<base>...HEAD` with staged, unstaged, and
untracked files from Git status. It tries `origin/main`, `main`, then `HEAD~1`
when you omit the base. Review the selection with `--dry-run` and add any
suites needed for changes that span modules.

Arguments after `--` go to libtest. You can pass `--nocapture`, `--ignored`,
or a test name. Targets with `harness = false` skip these arguments.
Use Cargo directly to change build features.

The runners set `VERVE_NO_SYSTEM_DIALOGS=1` for GPUI and use `--test-threads=1`
for the `modules code-cache` library tests to avoid cache directory conflicts.
Boa tests use `--manifest-path crates/boa/Cargo.toml`.

## 2. Module and feature reference

Append a selector from the first column to either runner. For example,
`node core` means `scripts/test.ps1 node core` or `bash scripts/test.sh node core`.
The targets summarize the packages, test binaries, and filters. Use
`--dry-run` to see the exact commands. Source paths are relative to `crates/`
unless they start with `../`.

### Node.js and networking

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `node core` | `verve --lib {buffer,encoding,intl,path,querystring,zlib}` + `--test core` | `verve/src/{node,assert,buffer,encoding,util,intl,zlib,events,blob,path,os,process,querystring,readline,string_decoder,timers,timing,url,node_url,url_pattern,domain,report,uncaught,native,lib,globals,jobs,vfs}*` |
| `node crypto` | `verve --lib crypto` + `--test node_io -- crypto:: crypto_asymmetric:: crypto_encrypted:: crypto_x509::` | `verve/src/crypto*` |
| `node stream` | `verve --lib stream` + `--test node_io -- stream:: streams:: stream_web::` | `verve/src/stream*`, `verve/src/streams.rs` |
| `node fs` | `verve --lib fs` + `--test fs` | `verve/src/fs*` |
| `node child` | `verve --lib child_process` + `--test node_io child_process::` + `--test run_as_node` | `verve/src/child_process*` |
| `node sqlite` | `verve --lib sqlite::` with the default `sqlite` feature | `verve/src/sqlite/` |
| `net http1` | `verve-http1` | `verve-http1/` |
| `net cache` | `verve-net --test cache` | `verve-net/src/cache*` |
| `net h2` | `verve-net --test http2` | `verve-net/src/http2.rs` |
| `net fetch` | `verve --lib fetch` + `--test net -- fetch:: fetch_network:: browser_net::` | `verve/src/fetch*`, `verve/src/browser_net*` |
| `net transport` | `verve-net --lib --test pool --test exchange --test backpressure --test tls` + `verve --test net -- network:: transport::` | `verve-net/`, `verve/src/network/`, `verve/src/sockets.rs`, `verve/src/transport.rs` |
| `net proxy` | `verve --lib network::proxy` + `--test net proxy::` | `verve/src/network/proxy.rs` |

### Module loading, isolation, and web APIs

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `modules cjs` | `verve --test modules_cli -- modules:: module_hooks:: module_source::` | `verve/src/{modules,cjs_exports,module_hooks,import_map,package_json}.rs` |
| `modules esm` | `verve --test modules_cli esm::` | `verve/src/esm*.rs` |
| `modules ts` | `verve --test modules_cli typescript::` | `verve/src/typescript.rs` |
| `modules code-cache` | `verve --lib code_cache -- --test-threads=1` + `--test modules_cli code_cache::` | `verve/src/code_cache*.rs` |
| `modules npm` | `verve --lib npm` + `--test modules_cli npm::` | `verve/src/npm/` |
| `isolation worlds` | `verve --test isolation -- worlds:: world_modules::` | `verve/src/world.rs` |
| `isolation workers` | `verve --test isolation -- worker:: worker_confinement:: worker_source::` | `verve/src/worker*.rs` |
| `isolation vm` | `verve --test isolation vm::` | `verve/src/vm.rs` |
| `isolation embedder` | `verve --test isolation -- isolate:: embedder_hooks:: remote_port::` | `verve/src/{isolate,embed,hooks,clone,alloc_tag,external_bytes}*` |
| `web events` | `verve --test web web_events::` | `verve/src/dom_events*` |
| `web messaging` | `verve --test web web_messaging::` | `verve/src/messaging*` |
| `web origin` | `verve --lib origin` + `--test web origin::` | `verve/src/origin.rs` |
| `web idb` | `verve --lib indexeddb` + `--test web indexeddb::` | `verve/src/indexeddb*` |

### CLI, Node-API, and ASAR

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `cli cli` | `verve --lib cli` + `--test modules_cli -- cli:: js_profile:: rebon::` | `verve/src/bin/verve.rs`, `verve/src/cli*.rs`, `verve/src/js_profile.rs` |
| `cli permission` | `verve --lib permission` + `--test modules_cli permission::` | `verve/src/permission.rs` |
| `cli wasm` | `verve --test modules_cli wasm::` | `verve/src/wasm.rs` |
| `cli jit` | `verve --features jit --test jit` | `verve/tests/jit.rs` and Verve JIT integration |
| `napi p0`, `napi p1`, `napi p2`, `napi p3` | `verve-napi --test addon_p0` through `addon_p3` | `verve-napi/` |
| `napi conformance` | `verve-napi --lib --test addon_conformance` | `verve-napi/` |
| `napi cli` | `verve --test napi_suite` | `verve/src/addon.rs` |
| `asar` | `verve-asar` unit and integration tests | `verve-asar/` |

### DOM and layout

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `dom core` | `verve-dom --features node --lib --test dom` | `verve-dom/src/{dom,arena,tree,shadow,xml,...}` |
| `dom css` | `verve-dom --test css` including `matrix::` | `verve-dom/src/css*` |
| `dom css-matrix` | `verve-dom --test css matrix::` covers layers, containers, nesting, `:has`, `:is`, `:where`, `color-mix`, math functions, logical properties, `<details>`, and fallbacks | `verve-dom/tests/css/matrix.rs` |
| `dom load` | `verve-dom --test loading` | `verve-dom/src/{load,frame,script,...}` |
| `dom editing` | `verve-dom --test events` | `verve-dom/src/{editing,input,form,...}` |
| `dom media` | `verve-dom --test canvas_media` with default features. See [feature-gated tests](#feature-gated-tests). | `verve-dom/src/{canvas,media,mse,...}` |
| `dom web` | `verve-dom --test web_apis` | `verve-dom/src/{fetch,xhr,cors,cookie,...}` |
| `layout taffy` | `cargo test --manifest-path crates/taffy/Cargo.toml --locked --lib` | `taffy/src/` |
| `layout flow` | `verve-layout --lib --test flow` | `verve-layout/src/` |
| `layout incremental` | `verve-layout --test incremental` | `verve-layout/src/incremental*` |
| `layout css-matrix` | `verve-layout --test css_feature_matrix` | `verve-layout/tests/css_matrix/` |
| `layout behavior` | `verve-layout --test behavior` | `verve-layout/tests/{behavior,chromium}/` |

### Electron and desktop rendering

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `electron app` | `verve-electron --lib --test app` including `app::main_programs` for main process, ASAR, and renderer Node-API integration | `verve-electron/src/` |
| `electron ipc` | `verve-electron --test ipc` | `verve-electron/src/ipc*` |
| `electron preload` | `verve-electron --test security_asar` | `verve-electron/src/preload*` |
| `electron net` | `verve-electron --test net_session` | `verve-electron/src/{net,protocol,session}*` |
| `electron system` | `verve-electron --test window` | `verve-electron/src/{system,menu,devtools}*` |
| `electron fixtures` | `verve-electron --test fixtures` | `../tests/electron/apps/` |
| `gpui shell`, `gpui render`, `gpui window` | `verve-gpui --test <feature>`. The `shell` suite also runs `--lib`. | `verve-gpui/` |
| `gpu parse`, `gpu surface`, `gpu webgpu`, `gpu webgl`, `gpu glsl` | `verve-gpu --test gpu` filtered by feature. All except `parse` also run matching library tests. | `verve-gpu/` |
| `page layout`, `page images`, `page media`, `page input` | `verve-page --test page` and matching library tests except for `input`. The `media` suite uses `media_broker::` in the integration tests. | `verve-page/` |
| `webview dom`, `webview input`, `webview screenshot`, `webview plan` | `verve-webview --lib` with filters for DOM views, input, screenshots, or render plans | `verve-webview/` |

### Browser

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `browser window` | [Rune window tests](browser-gui.zh-CN.md#离线复现与截图) (Chinese), `verve-browser-rune`, `rune`, `renderer_process`, `renderer_process_interaction`, and `renderer_failure` | `verve-browser/` |
| `browser tabs`, `browser policy` | `verve-browser --lib` and `--test browser` filtered by feature | `verve-browser/` |
| `browser guest`, `browser gpu-smoke` | `verve-browser --lib page_guest::` or `--test gpu_smoke` | `verve-browser/` |
| `browser components` | Component crate and integration tests across the browser, GPUI, Electron, and Rune | `verve-browser-components/`, `verve-browser/`, `verve-gpui/`, `verve-electron/` |
| `browser setup` | `verve-setup` | `verve-setup/` |

The default `browser` suite runs `browser window` with Rune first. It then runs
the default GPUI build with `--lib`, `browser`, `gpu_smoke`, `check`, and the
three renderer test binaries. Run `browser components` and `browser setup`
separately.

### Boa and JIT

| Selector | Test targets and filters | Source paths |
|---|---|---|
| `boa heap` | `boa_heap` | `boa/core/heap/` |
| `boa mir` | `boa_mir` | `boa/core/mir/` |
| `boa masm` | `boa_masm` | `boa/core/masm/` |
| `boa regex` | `boa_regex` | `boa/core/regex/` |
| `boa jit-t1` | `boa_jit --lib tests::j6_baseline::` on `x86_64` and `aarch64` | `boa/core/jit/src/tests/j6_baseline.rs` |
| `boa jit-t2` | `boa_jit --lib tests::j7_opt::`. Append `:<name>` to the selector for `arith`, `collections`, `deopt`, `diff`, `gc`, `ic`, `inline`, `osr`, or `strings`. | `boa/core/jit/src/tests/j7_opt/` |
| `boa builtins` | `boa_builtins` | `boa/core/builtins/` |
| `boa engine` | `boa_core --lib` and `boa_engine --features jit --tests` | `boa/core/{core,engine}/` |
| `jit t1`, `jit t2`, `jit verve` | Baseline JIT, optimizing JIT, or `verve --features jit --test jit` | `boa/core/jit/src/{baseline,opt}/`, `verve/tests/jit.rs` |
| `jit diff` | `j7_opt::diff` compares T0, T1, T2, and default execution across eight fixed seeds. Also checks randomized deoptimization and moving GC. | `boa/core/jit/src/tests/j7_opt/diff.rs` |
| `jit stress` | Three `j7_opt::` runs with `BOA_T2_SYNC=1`. Each run adds one configuration listed below. | `boa/core/core/src/vm/{jit,options}.rs` |
| `jit fuzz-check` | `boa_jit --features fuzz --lib tests::j7_opt::diff::` with finite and unlimited instruction budgets | `boa/core/jit/src/tests/j7_opt/diff.rs` |

The default `jit` suite runs `t1`, `t2`, `diff`, and `verve`. Run `jit stress`
and `jit fuzz-check` separately. The stress runs cover these configurations.

1. `BOA_DEOPT_STRESS=first`
2. `BOA_GC_MOVE_ALL=1 BOA_HEAP_VERIFY=1`
3. `BOA_INVALIDATE_STRESS=1`

### Fuzzing and instruction budgets

On Linux or macOS, run `cargo fuzz run <target>` from
[the Boa fuzz crate](../crates/boa/tests/fuzz/). It uses `libfuzzer-sys`,
`arbitrary`, and the `boa_engine` feature `fuzz`. The three targets are
`parser-idempotency`, `bytecompiler-implied`, and `vm-implied`. The compiler
target sets the instruction budget to zero. The VM target uses `1 << 16`.

With `fuzz` enabled, `ContextBuilder` defaults to `usize::MAX`. This leaves
the instruction budget unlimited and allows JIT compilation. A finite budget
disables the JIT and raises `NoInstructionsRemain` when execution exhausts
the budget. Run `scripts/test.ps1 jit fuzz-check` to verify both paths.

The Fuzzilli REPRL runner is planned for [stage J0-3](jit-v2/09-stages.md).
See the [verification plan](jit-v2/08-verification.md) for details.
Use `jit diff` and `jit stress` for the current local and CI checks.

### Feature-gated tests

Run these checks separately with the required Cargo features.

```sh
# Canvas disabled
cargo test -p verve-dom --no-default-features --test canvas_media canvas_off::

# WebGL and WebGPU
cargo test -p verve-dom --features gpu --test canvas_media -- webgl:: webgpu::

# JIT integration in Electron isolates
cargo test -p verve-electron --features jit --test security_asar jit::
```

## 3. Mark ignored tests

Every ignored test must include a reason beginning with one of the prefixes
below. A bare `#[ignore]` is invalid.

```rust
#[test]
#[ignore = "bench: cascade microbenchmark, run with --release -- --ignored --nocapture"]
fn cascade_hot_loop() { /* ... */ }
```

| Prefix | When to use it | How to run |
|---|---|---|
| `bench:` | Microbenchmarks without hard timing assertions | `cargo test --release -p <crate> --test <name> -- --ignored --nocapture` |
| `gui:` | Native windows, screenshot comparisons, the clipboard, system tray, recycle bin, or DPAPI | On a desktop, run `cargo test -p <crate> --test <name> -- --ignored`. |
| `net:` | External services, public DNS, or a remote npm registry | Connect to the network, set the documented environment variables, and append `-- --ignored`. |
| `corpus:` | Large external datasets or community plugin packages, as in `tests/corpus.rs` | Prepare the corpus directory and append `-- --ignored`. |
| `slow:` | Long stress runs or checks that build a separate release binary | Run the selected test separately with `-- --ignored`. |

## 4. Organize test files

1. **Use an existing test suite whenever possible.** Cargo compiles and links
   each top-level `tests/<name>.rs` as a separate binary. Add cases to the
   relevant feature file or a submodule such as
   `crates/verve-layout/tests/css_matrix/<topic>.rs`,
   `crates/boa/core/jit/src/tests/j7_opt/<topic>.rs`, or `tests/<domain>/mod.rs`.
   Create a top-level target only for a new domain that fits no existing suite.
   Update both test runners and the tables above in the same change.
2. **Keep new files within the 1,500-line limit** enforced by
   [the style check](../scripts/style-check.sh). Aim for 1,000 lines or fewer.
   Split larger suites into `<suite>/mod.rs` and topic files. Put shared
   fixtures in `tests/common/` or `tests/support/` to avoid duplication.
3. **Check that gated tests actually run.** For a condition such as
   `#[cfg(all(feature = "jit", target_arch = "x86_64"))]`, run the suite in a
   CI job with the matching architecture and features. Use `-- --list` with the
   same filters and fail the job if the test count is zero. A run that selects
   zero tests on `aarch64` provides no coverage for an `x86_64` suite.

## 5. CI checks

- [Style](../.github/workflows/style.yml) runs `cargo fmt --all --check`,
  `scripts/style-check.sh`, and
  `cargo clippy --locked --workspace --all-targets -- -D warnings`.
- [Module tests](../.github/workflows/ci-modules.yml) use the Git diff to
  select jobs that call `bash scripts/test.sh <module>`. The Boa job checks
  both JIT tiers on x86_64. JIT changes and manual runs also trigger
  `jit diff`, `jit stress`, and `jit fuzz-check`.
- [JIT and platform checks](../.github/workflows/macos-jit.yml) probe
  `MAP_JIT` signing on macOS for aarch64 and x86_64. They run runtime and JIT
  regressions on macOS aarch64 and check `boa_masm`, `boa_mir`, `boa_regex`,
  both JIT tiers, and Verve JIT integration on Linux x86_64. The Linux job
  verifies that `j6_baseline`, `j7_opt`, and `verve --features jit --test jit`
  each match tests. DOM and cache checks run on Linux, Windows, and macOS.
- [Electron](../.github/workflows/electron.yml) runs headless end-to-end tests
  on Linux and Windows.
