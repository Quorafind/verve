# Verve 测试体系与执行规范

> 本文是 Verve 仓库测试组织、增量执行、忽略标记与 CI 门禁的单一权威参考。
> 核心原则：**按模块区分 + 模块内按功能区分**，开发与自查一律运行精准受影响测试集，严禁在本地随意执行全量 `cargo test --workspace`。

## 1. 统一测试入口（`scripts/test.ps1` / `scripts/test.sh`）

零外部依赖的跨平台入口脚本，PowerShell（Windows）与 Bash（Linux/macOS/Git Bash）参数与行为完全对齐：

```powershell
# 查看全部 18 个模块、子功能及对应源码映射
scripts/test.ps1 list
bash scripts/test.sh list

# 运行单个模块下的单个子功能
scripts/test.ps1 net http1
scripts/test.ps1 boa jit-t2:arith

# 运行整个模块（该模块下所有安全默认测试）
scripts/test.ps1 layout

# 按 Git 变更自动计算最小测试集（合并 <base>...HEAD 与工作区未提交改动）
scripts/test.ps1 changed --dry-run          # 仅打印将执行的命令
scripts/test.ps1 changed main               # 指定基线分支并执行

# 透传额外的 cargo test / libtest 参数（如 --nocapture、--ignored、用例名过滤）
scripts/test.ps1 net http1 -- --nocapture
scripts/test.ps1 boa jit-t2:deopt -- --nocapture
```

> 说明：`gpui` 模块会自动注入 `VERVE_NO_SYSTEM_DIALOGS=1`；`modules code-cache` 的库单测会自动附加 `--test-threads=1` 避免并发争抢缓存目录；`boa` 模块会自动附加 `--manifest-path crates/boa/Cargo.toml`。

---

## 2. 模块 → 功能 → 命令 → 源码速查表

| 模块 | 子功能 | 推荐命令（`scripts/test.ps1` / `test.sh`） | 实际映射的核心测试目标 | 对应源码目录 / 文件 |
|---|---|---|---|---|
| `node` | `core` | `scripts/test.ps1 node core` | `verve --lib {buffer,encoding,intl,path,querystring,zlib}` + `--test core` | `crates/verve/src/{node,assert,buffer,encoding,util,intl,zlib,events,blob,path,os,process,querystring,readline,string_decoder,timers,timing,url,node_url,url_pattern,domain,report,uncaught,native,lib,globals,jobs,vfs}*` |
| `node` | `crypto` | `scripts/test.ps1 node crypto` | `verve --lib crypto` + `--test node_io -- crypto:: crypto_asymmetric:: crypto_encrypted:: crypto_x509::` | `crates/verve/src/crypto*` |
| `node` | `stream` | `scripts/test.ps1 node stream` | `verve --lib stream` + `--test node_io -- stream:: streams:: stream_web::` | `crates/verve/src/stream*`, `crates/verve/src/streams.rs` |
| `node` | `fs` | `scripts/test.ps1 node fs` | `verve --lib fs` + `--test fs` | `crates/verve/src/fs*` |
| `node` | `child` | `scripts/test.ps1 node child` | `verve --lib child_process` + `--test node_io child_process::` + `--test run_as_node` | `crates/verve/src/child_process*` |
| `node` | `sqlite` | `scripts/test.ps1 node sqlite` | `verve --lib sqlite::`（默认 features 已含 `sqlite`） | `crates/verve/src/sqlite/` |
| `net` | `http1` | `scripts/test.ps1 net http1` | `verve-http1` 全量单测 | `crates/verve-http1/` |
| `net` | `cache` | `scripts/test.ps1 net cache` | `verve-net --test cache` | `crates/verve-net/src/cache*` |
| `net` | `h2` | `scripts/test.ps1 net h2` | `verve-net --test http2` | `crates/verve-net/src/http2.rs` |
| `net` | `fetch` | `scripts/test.ps1 net fetch` | `verve --lib fetch` + `--test net -- fetch:: fetch_network:: browser_net::` | `crates/verve/src/fetch*`, `crates/verve/src/browser_net*` |
| `net` | `transport` | `scripts/test.ps1 net transport` | `verve-net --lib --test pool exchange backpressure tls` + `verve --test net -- network:: transport::` | `crates/verve-net/`, `crates/verve/src/network/`, `crates/verve/src/sockets.rs`, `crates/verve/src/transport.rs` |
| `net` | `proxy` | `scripts/test.ps1 net proxy` | `verve --lib network::proxy` + `--test net proxy::` | `crates/verve/src/network/proxy.rs` |
| `modules` | `cjs` | `scripts/test.ps1 modules cjs` | `verve --test modules_cli -- modules:: module_hooks:: module_source::` | `crates/verve/src/{modules,cjs_exports,module_hooks,import_map,package_json}.rs` |
| `modules` | `esm` | `scripts/test.ps1 modules esm` | `verve --test modules_cli esm::` | `crates/verve/src/esm*.rs` |
| `modules` | `ts` | `scripts/test.ps1 modules ts` | `verve --test modules_cli typescript::` | `crates/verve/src/typescript.rs` |
| `modules` | `code-cache` | `scripts/test.ps1 modules code-cache` | `verve --lib code_cache -- --test-threads=1` + `--test modules_cli code_cache::` | `crates/verve/src/code_cache*.rs` |
| `modules` | `npm` | `scripts/test.ps1 modules npm` | `verve --lib npm` + `--test modules_cli npm::` | `crates/verve/src/npm/` |
| `isolation` | `worlds` | `scripts/test.ps1 isolation worlds` | `verve --test isolation -- worlds:: world_modules::` | `crates/verve/src/world.rs` |
| `isolation` | `workers` | `scripts/test.ps1 isolation workers` | `verve --test isolation -- worker:: worker_confinement:: worker_source::` | `crates/verve/src/worker*.rs` |
| `isolation` | `vm` | `scripts/test.ps1 isolation vm` | `verve --test isolation vm::` | `crates/verve/src/vm.rs` |
| `isolation` | `embedder` | `scripts/test.ps1 isolation embedder` | `verve --test isolation -- isolate:: embedder_hooks:: remote_port::` | `crates/verve/src/{isolate,embed,hooks,clone,alloc_tag,external_bytes}*` |
| `web` | `events` | `scripts/test.ps1 web events` | `verve --test web web_events::` | `crates/verve/src/dom_events*` |
| `web` | `messaging` | `scripts/test.ps1 web messaging` | `verve --test web web_messaging::` | `crates/verve/src/messaging*` |
| `web` | `origin` | `scripts/test.ps1 web origin` | `verve --lib origin` + `--test web origin::` | `crates/verve/src/origin.rs` |
| `web` | `idb` | `scripts/test.ps1 web idb` | `verve --lib indexeddb` + `--test web indexeddb::` | `crates/verve/src/indexeddb*` |
| `cli` | `cli` | `scripts/test.ps1 cli cli` | `verve --lib cli` + `--test modules_cli -- cli:: js_profile:: rebon::` | `crates/verve/src/bin/verve.rs`, `crates/verve/src/cli*.rs`, `crates/verve/src/js_profile.rs` |
| `cli` | `permission` | `scripts/test.ps1 cli permission` | `verve --lib permission` + `--test modules_cli permission::` | `crates/verve/src/permission.rs` |
| `cli` | `wasm` | `scripts/test.ps1 cli wasm` | `verve --test modules_cli wasm::` | `crates/verve/src/wasm.rs` |
| `cli` | `jit` | `scripts/test.ps1 cli jit` | `verve --features jit --test jit` | `crates/verve/tests/jit.rs` 与 `verve` JIT 接线 |
| `napi` | `p0` / `p1` / `p2` / `p3` | `scripts/test.ps1 napi p0`（等） | `verve-napi --test addon_p0`（`p1`/`p2`/`p3`） | `crates/verve-napi/` |
| `napi` | `conformance` | `scripts/test.ps1 napi conformance` | `verve-napi --lib --test addon_conformance` | `crates/verve-napi/` |
| `napi` | `cli` | `scripts/test.ps1 napi cli` | `verve --test napi_suite` | `crates/verve/src/addon.rs` |
| `asar` | *(默认)* | `scripts/test.ps1 asar` | `verve-asar`（单测 + `asar` 集成测试） | `crates/verve-asar/` |
| `dom` | `core` | `scripts/test.ps1 dom core` | `verve-dom --lib --test dom` | `crates/verve-dom/src/{dom,arena,tree,shadow,xml,...}` |
| `dom` | `css` | `scripts/test.ps1 dom css` | `verve-dom --test css`（含 `css::matrix`） | `crates/verve-dom/src/css*` |
| `dom` | `css-matrix` | `scripts/test.ps1 dom css-matrix` | `verve-dom --test css matrix::`（`@layer`/`@container`/Nesting/`:has`/`:is`/`:where`/`color-mix`/数学函数/逻辑属性/`<details>`/降级探针） | `crates/verve-dom/tests/css/matrix.rs` |
| `dom` | `load` | `scripts/test.ps1 dom load` | `verve-dom --test loading` | `crates/verve-dom/src/{load,frame,script,...}` |
| `dom` | `editing` | `scripts/test.ps1 dom editing` | `verve-dom --test events` | `crates/verve-dom/src/{editing,input,form,...}` |
| `dom` | `media` | `scripts/test.ps1 dom media` | `verve-dom --test canvas_media`（注：`canvas_off` 需 `--no-default-features`；`webgl`/`webgpu` 需 `--features gpu`） | `crates/verve-dom/src/{canvas,media,mse,...}` |
| `dom` | `web` | `scripts/test.ps1 dom web` | `verve-dom --test web_apis` | `crates/verve-dom/src/{fetch,xhr,cors,cookie,...}` |
| `layout` | `taffy` | `scripts/test.ps1 layout taffy` | `cargo test --manifest-path crates/taffy/Cargo.toml --locked --lib` | `crates/taffy/src/` |
| `layout` | `flow` | `scripts/test.ps1 layout flow` | `verve-layout --lib --test flow` | `crates/verve-layout/src/` |
| `layout` | `incremental` | `scripts/test.ps1 layout incremental` | `verve-layout --test incremental` | `crates/verve-layout/src/incremental*` |
| `layout` | `css-matrix` | `scripts/test.ps1 layout css-matrix` | `verve-layout --test css_feature_matrix` | `crates/verve-layout/tests/css_matrix/` |
| `layout` | `behavior` | `scripts/test.ps1 layout behavior` | `verve-layout --test behavior` | `crates/verve-layout/tests/{behavior,chromium}/` |
| `electron` | `app` | `scripts/test.ps1 electron app` | `verve-electron --lib --test app`（含 `app::main_programs` 主进程/ASAR/渲染器 N-API 集成测试） | `crates/verve-electron/src/` |
| `electron` | `ipc` | `scripts/test.ps1 electron ipc` | `verve-electron --test ipc` | `crates/verve-electron/src/ipc*` |
| `electron` | `preload` | `scripts/test.ps1 electron preload` | `verve-electron --test security_asar` | `crates/verve-electron/src/preload*` |
| `electron` | `net` | `scripts/test.ps1 electron net` | `verve-electron --test net_session` | `crates/verve-electron/src/{net,protocol,session}*` |
| `electron` | `system` | `scripts/test.ps1 electron system` | `verve-electron --test window` | `crates/verve-electron/src/{system,menu,devtools}*` |
| `electron` | `fixtures` | `scripts/test.ps1 electron fixtures` | `verve-electron --test fixtures` | `tests/electron/apps/` |
| `gpui` | `shell` / `render` / `window` | `scripts/test.ps1 gpui [shell\|render\|window]` | `VERVE_NO_SYSTEM_DIALOGS=1 cargo test -p verve-gpui --test {shell,render,window}` | `crates/verve-gpui/` |
| `gpu` | `parse` / `surface` / `webgpu` / `webgl` / `glsl` | `scripts/test.ps1 gpu [feature]` | `verve-gpu --lib --test gpu`（单顶层 harness 按功能子模块过滤） | `crates/verve-gpu/` |
| `page` | `layout` / `images` / `media` / `input` | `scripts/test.ps1 page [feature]` | `verve-page --lib --test page`（单顶层 harness 按功能子模块过滤） | `crates/verve-page/` |
| `webview` | `dom` / `input` / `screenshot` / `plan` | `scripts/test.ps1 webview [feature]` | `verve-webview --lib`（按 `dom_view`/`keymap`/`screenshot`/`plan` 等子模块过滤） | `crates/verve-webview/` |
| `browser` | `window` / `tabs` / `policy` / `guest` / `gpu-smoke` | `scripts/test.ps1 browser [feature]` | `window` 使用 [Rune 整窗截图和交互](browser-gui.zh-CN.md#离线复现与截图)。全量先测 Rune，再执行默认的 `--lib --test browser --test gpu_smoke` | `crates/verve-browser/` |
| `boa` | `heap` | `scripts/test.ps1 boa heap` | `cargo test --manifest-path crates/boa/Cargo.toml -p boa_heap` | `crates/boa/core/heap/` |
| `boa` | `mir` | `scripts/test.ps1 boa mir` | `cargo test --manifest-path crates/boa/Cargo.toml -p boa_mir` | `crates/boa/core/mir/` |
| `boa` | `masm` | `scripts/test.ps1 boa masm` | `cargo test --manifest-path crates/boa/Cargo.toml -p boa_masm` | `crates/boa/core/masm/` |
| `boa` | `regex` | `scripts/test.ps1 boa regex` | `cargo test --manifest-path crates/boa/Cargo.toml -p boa_regex` | `crates/boa/core/regex/` |
| `boa` | `jit-t1` | `scripts/test.ps1 boa jit-t1` | `boa_jit --lib tests::j6_baseline::`（`x86_64` / `aarch64`） | `crates/boa/core/jit/src/tests/j6_baseline.rs` |
| `boa` | `jit-t2` | `scripts/test.ps1 boa jit-t2` 或 `jit-t2:<submod>` | `boa_jit --lib tests::j7_opt::`（子模块：`arith`/`collections`/`deopt`/`diff`/`gc`/`ic`/`inline`/`osr`/`strings`） | `crates/boa/core/jit/src/tests/j7_opt/` |
| `boa` | `engine` | `scripts/test.ps1 boa engine` | `boa_core --lib` 和 `boa_engine --features jit --tests` | `crates/boa/core/{core,engine}/` |
| `jit` | `t1` / `t2` / `verve` | `scripts/test.ps1 jit [t1\|t2\|verve]` | T1 baseline / T2 optimizing / `verve --features jit --test jit` | `crates/boa/core/jit/src/{baseline,opt}/`, `crates/verve/tests/jit.rs` |
| `jit` | `diff` | `scripts/test.ps1 jit diff` | 8 种子确定性 `T0 == T1 == T2 == Default` 差分测试 + 随机 deopt/moving-GC 差分测试（`j7_opt::diff`） | `crates/boa/core/jit/src/tests/j7_opt/diff.rs` |
| `jit` | `stress` | `scripts/test.ps1 jit stress` | 3 组压力矩阵跑 `j7_opt::`：`BOA_T2_SYNC=1 BOA_DEOPT_STRESS=first`、`BOA_T2_SYNC=1 BOA_GC_MOVE_ALL=1 BOA_HEAP_VERIFY=1`、`BOA_T2_SYNC=1 BOA_INVALIDATE_STRESS=1` | `crates/boa/core/core/src/vm/{jit,options}.rs` |
| `jit` | `fuzz-check` | `scripts/test.ps1 jit fuzz-check` | `boa_jit --features fuzz --lib tests::j7_opt::diff::`（验证无限和有限指令预算下的 JIT 行为） | `crates/boa/core/jit/src/tests/j7_opt/diff.rs` |

### 模糊测试（Fuzz）与 Fuzzilli 入口盘点

- **现有 `cargo-fuzz` 入口（`crates/boa/tests/fuzz/`）**：独立 crate `boa_fuzz`（`libfuzzer-sys` + `arbitrary`），包含 `parser-idempotency`、`bytecompiler-implied`、`vm-implied` 三个语法感知 target，依赖 `boa_engine = { features = ["fuzz"] }` 并设置 `instructions_remaining(1 << 16)`；需在 Linux/macOS 下使用 `cargo fuzz run` 执行。
- **JIT 与 fuzz 指令预算**。`crates/boa/core/jit/src/baseline/mod.rs` 仅在 `instructions_remaining != usize::MAX` 时禁用 JIT，当显式通过 `ContextBuilder::new().instructions_remaining(usize::MAX).build()` 构造无预算限制上下文时，T1/T2 JIT 完全激活（已由 `scripts/test.ps1 jit fuzz-check` 守护；注意 `ContextBuilder::default()` 在 `feature = "fuzz"` 下默认 `instructions_remaining = 0`，因此未设预算的 `Context::default()` 会立即触发 `NoInstructionsRemain`）。
- **Fuzzilli REPRL 外壳**：尚未落地独立二进制（规划见 `docs/jit-v2/08-verification.md` 与 `docs/jit-v2/09-stages.md` 中的 `J0-3`）；当前由 `scripts/test.ps1 jit diff` 与 `scripts/test.ps1 jit stress` 提供本地与 CI 差分/压力防线。

### 特殊 Feature 门控测试

部分测试需要显式开关 Cargo feature，不属于默认 feature 集，单独验证时请运行：

- `cargo test -p verve-dom --no-default-features --test canvas_media canvas_off::`（关闭 `canvas` feature 校验）
- `cargo test -p verve-dom --features gpu --test canvas_media -- webgl:: webgpu::`（WebGL / WebGPU）
- `cargo test -p verve-electron --features jit --test security_asar jit::`（Electron isolate JIT 集成）

---

## 3. `#[ignore]` 分类规范

禁止裸写无原因的 `#[ignore]`。所有被忽略的测试**必须**附带标准前缀，方便按类别筛选与定期审计：

```rust
#[test]
#[ignore = "bench: cascade microbenchmark, run with --release -- --ignored --nocapture"]
fn cascade_hot_loop() { ... }
```

| 前缀 | 含义与适用场景 | 手动执行方式 |
|---|---|---|
| `bench:` | 性能/耗时微基准测试（无硬性时间断言，需 `--release`） | `cargo test --release -p <crate> --test <name> -- --ignored --nocapture` |
| `gui:` | 打开真实 OS 窗口、截图对比、操作真实剪贴板/托盘/回收站/DPAPI 等桌面交互 | 本地桌面环境：`cargo test -p <crate> --test <name> -- --ignored` |
| `net:` | 依赖真实外网、公共 DNS 或远程 npm registry | 联网环境按测试文档准备环境变量后加 `-- --ignored` |
| `corpus:` | 依赖仓库外大体积语料库/真实社区插件包（如 `tests/corpus.rs`） | 准备语料目录后加 `-- --ignored` |
| `slow:` | 耗时较长（如长时压力测试、需额外构建的 release 可执行文件检查） | 按需单独运行并加 `-- --ignored` |

---

## 4. 测试目录组织纪律（硬性规定）

1. **禁止在 `tests/` 根目录随意新增零散顶层 `.rs` 文件**：
   - 每个顶层 `tests/<name>.rs` 都会让 Cargo 独立编译并链接一个全新二进制，显著拖慢构建与磁盘开销。
   - 新增测试用例必须归入对应**模块的功能测试文件**或**功能子目录模块**（例如 `crates/verve-layout/tests/css_matrix/<topic>.rs`、`crates/boa/core/jit/src/tests/j7_opt/<topic>.rs`、`tests/<domain>/mod.rs`）。
   - 仅当新建一个独立功能域且无法归入现有功能测试时，才允许新增顶层入口，并**必须同步更新** `scripts/test.ps1`、`scripts/test.sh` 与本文速查表。
2. **单文件长度红线**：
   - 新测试文件同样受 `scripts/style-check.sh` 限制（≤ 1,500 行；推荐单文件 ≤ 1,000 行），超过即按主题拆成 `<suite>/mod.rs` + 子模块。
   - 公共测试夹具统一放进 `tests/common/` 或 `tests/support/`，禁止在多个测试文件间复制粘贴样板代码。
3. **禁止架构/Feature 静默伪绿灯**：
   - 若测试文件顶部有 `#[cfg(all(feature = "jit", target_arch = "x86_64"))]` 等条件门控，**必须**在匹配该架构与 feature 的 CI job 中运行，并对 `-- --list` 断言用例数 > 0，绝不允许在 `aarch64` 上把 `0 passed` 当作通过。

---

## 5. CI 门禁与模块触发

仓库 CI 按职责拆分，避免单模块改动触发全仓编译测试：

- **`.github/workflows/style.yml`**：全仓 `cargo fmt --all --check`、`scripts/style-check.sh`、`cargo clippy --locked --workspace --all-targets -- -D warnings`。
- **`.github/workflows/ci-modules.yml`**：通过 `git diff` 自动识别受影响模块，仅触发对应模块的测试 job（调用 `scripts/test.sh <module>`），并包含 `boa`（真 x86_64 JIT）与 `jit-stress`（JIT 路径变更或手动触发：`jit diff`、`jit stress`、`jit fuzz-check`）门禁。
- **`.github/workflows/macos-jit.yml`**：macOS 专属 `MAP_JIT` 签名探针（`aarch64` + `x86_64`）与 `aarch64` 回归，同时提供 `jit-x86_64`（`ubuntu-latest`）真 x86_64 JIT 门禁（`boa_masm`、`boa_mir`、`boa_regex`、`j6_baseline`、`j7_opt`、`verve --features jit --test jit`，并校验非零用例数）。
- **`.github/workflows/electron.yml`**：Electron 无头端到端测试（Linux + Windows）。
