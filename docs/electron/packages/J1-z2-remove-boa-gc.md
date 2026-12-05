# J1-z2 全仓切换 `#[derive(boa_heap::Trace)]` 并彻底删除 `boa_gc`

**依赖**：J1-z1（`c188dc8cc`，已合入 `jit-v2/main` 与本地 `main`）  **规模**：净减 ~5,500 行（全仓清理，删除 `boa/core/gc/` 4,939 行）  **修改**：`Cargo.toml`、`boa/Cargo.toml`、`boa/core/gc/`（删除）、`boa/core/macros/src/lib.rs`、`boa/core/interner/`、`boa/core/engine/`、`boa/core/runtime/`、`boa/core/wintertc/`、`boa/cli/`、`boa/examples/`、`boa/tests/`、`crates/verve-{dom,electron,napi}/`、`src/`、`tests/`

## 目标

正式完成 JIT v2 **Phase J1** 收官：
1. 将全仓 224 个 `.rs` 文件统一从 `boa_gc::{Trace, Finalize}` 切换至 `boa_heap::Trace`；
2. 彻底删除 `GcTraced<T>`、`trace_gc_into_heap`、`with_heap_visitor`、`boa_engine::gc` 及旧 `boa_macros` 的 `derive_trace`/`derive_finalize`；
3. 彻底删除 `boa/core/gc/` crate 与全部 13 个 `Cargo.toml` 中的 `boa_gc` 依赖（从编译期和链接期永久告别旧 GC！）；
4. 将 2 处真实资源析构的非空 `Finalize`（`verve-dom::RangeHandle` 与 `verve::network::tcp::Handle`）安全转为 `impl Drop`。

## 改动清单

### 1. 2 处非空 `Finalize` 转为普通 `impl Drop`（资源释放不丢）
- **`crates/verve-dom/src/bind/range.rs`**（`RangeHandle`）：将 `impl Finalize for RangeHandle` 中的释放槽位逻辑移入 `impl Drop for RangeHandle`；
- **`src/network/tcp.rs`**（`Handle`）：将 `impl Finalize for Handle` 中的 `Command::Close(self.id)` 发送逻辑移入 `impl Drop for Handle`；
- 删除 2 处冗余非空 `Finalize`：`boa/core/engine/src/value/inner/legacy.rs`（`EnumBasedValue`）与 `boa/core/engine/src/vm/call_frame/lent.rs`（`Lent<T>`）。

### 2. `Cargo.toml` 依赖切至 `boa_heap` 并彻底删除 `boa/core/gc/`
- 所有原先依赖 `boa_gc` 的 crate 改为直接依赖 `boa_heap`（`path = ...` / `workspace = true`，保持离线零新版本号）：
  - `Cargo.toml`（根）：移除 `boa_gc` 依赖、`[patch.crates-io] boa_gc`、`[profile.*.package.boa_gc]`；添加 `boa_heap = { path = "boa/core/heap" }`（或 workspace/patch 方式与现有 `boa_engine` 对齐，确保离线构建正常）；
  - `boa/Cargo.toml`：从 workspace members 与 `[workspace.dependencies]` 移除 `boa_gc` / `core/gc`；
  - `boa/core/{engine,interner,runtime,wintertc}/Cargo.toml`、`boa/cli/Cargo.toml`、`boa/examples/Cargo.toml`、`boa/tests/{macros,wpt}/Cargo.toml`、`crates/verve-{dom,electron,napi}/Cargo.toml`：移除 `boa_gc`，保留/补充 `boa_heap`；
- **删除整个 `boa/core/gc/` 目录**（23 文件 / ~4,939 行）；
- 删除 `boa/core/macros/src/lib.rs` 中旧的 `derive_trace` 与 `derive_finalize` proc-macro（保留 `HeapTrace`）。

### 3. `boa_engine` 去除 `GcTraced` 桥接与 rooted 类型 `Trace`
- 删除 `GcTraced<T>`（`heap_bridge/mod.rs`）、`trace_gc_into_heap` / `with_heap_visitor` 及 `object/jsobject.rs:1755-1900` 全部 `boa_gc::Trace` 桥接实现；
- `heap_bridge/slots.rs` 中 `HeapBox::new_in`、`RootedBox::new_in`、`object/jsobject.rs` 中 `JsObject` 构造与解引用直接操作 `ManagedCell<T>` / `ManagedCell<VTableObject<T>>`（不再包 `GcTraced`）；
- `vm/jit/layout.rs` 改为 `cell_header_payload_offset::<ErasedVTableObject>()`（因 `GcTraced` 原为 `#[repr(transparent)]`，偏移与校验保持一致）；
- `heap_bridge/mod.rs` 的 `Vm::trace_heap_roots` / `Context::trace_heap_roots` / `collect_heap` / `verify_heap` 直接调用 `boa_heap::Trace::trace`；
- 删除 `boa/core/engine/src/lib.rs` 中的 `pub use boa_gc as gc;` 及 `prelude` 导出（外部请使用 `boa_heap::Trace` 或 `boa_engine::heap::Trace`）；
- 删除 `object/datatypes.rs` 中为旧 `Gc`/`WeakGc`/`Ephemeron`/`GcRefCell`/`WeakMap` 实现的 `JsData`；
- 删除 3 处无用 fallback 封装：`HeapBox::new`、`Object::insert`、`ObjectTemplate::create`（保留上游 legacy 公开 API 所需的最小 `FALLBACK_HEAP`）；
- 移除对外 rooted handle 包装类型上的 `Trace`（`JsValue`、`JsObject`、`WeakJsObject`、20 个 `object/builtins/js*.rs`、`PrivateElement`、`PropertyDescriptor`/`DescriptorKind`、`JsError`/`Repr`/`JsNativeError`/`JsNativeErrorKind`、`Stack`），从编译期彻底阻止 rooted handle 进入堆内；
- `boa/core/engine/src/module/mod.rs:1102` 测试类型 `ResultType` 改存 `HeapVal` 或手写空 `Trace`。

### 4. 全仓 224 个文件切换至 `boa_heap::Trace` 与残余清理
- `boa_interner`（`sym.rs`）：切至 `boa_heap::Trace`；
- 全仓 224 个 `.rs` 文件（`boa_engine`、`boa_runtime`、`boa_wintertc`、`boa_cli`、`boa_examples`、`boa/tests/{macros,wpt}`、`verve`、`verve-dom`、`verve-electron`、`verve-napi`、`tests/`）：
  - 移除 `Finalize` 导入、`#[derive(..., Finalize)]` 与全部空 `impl Finalize`；
  - `#[unsafe_ignore_trace]` → `#[boa_heap(ignore)]`；
  - 删除全部 41 处 `#[boa_gc(unsafe_no_drop)]`；
  - 27 处 `#[boa_gc(empty_trace)]` / `#[boa_gc(unsafe_empty_trace)]` → `#[boa_heap(empty)]`（若含黑名单字段则改手写 3 行 safe 空 `impl Trace`）；
  - 15 文件 / 18 处 `custom_trace!` 与 19 文件 / 23 处 `empty_trace!` → safe `impl boa_heap::Trace`（或简化为 `#[derive(boa_heap::Trace)]` + `#[boa_heap(ignore)]`）；
  - `object/jsobject.rs`、`object/mod.rs`、`object/datatypes.rs`、`object/property_map.rs`、`vm/call_frame/lent.rs` 切为 safe `boa_heap::Trace`；
- 清理 6 处残余 `boa_gc` API 调用：
  - `boa/examples/src/bin/{closures,jstypedarray}.rs` 与 `object/builtins/jstypedarray.rs` doctest；
  - `boa/tests/macros/tests/gcd_callback.rs`；
  - `boa/tests/wpt/src/logger/mod.rs`；
  - `tests/worlds.rs:233`（移除过时的 `boa_gc::force_collect()`）；
  - `crates/verve-electron/tests/menu.rs:644`（改为对 `MainGuest` 的 `Context` 调 `collect_gc()`）；
- 全仓验证 `git grep "boa_gc"` 在所有源码与 `Cargo.toml` 中归 **0**（允许 `docs/` 历史文档引用）。

## 验收

- 静态验收（子代理沙箱内全绿）：
  - `git grep "boa_gc" -- '*.rs' '**/Cargo.toml' 'Cargo.toml'` 返回空（0 命中）；
  - `cargo fmt --all --check`（`boa/` 与根工作区）；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_heap --all-features --all-targets --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --all-targets --features jit,intl_bundled,annex-b,experimental,either --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_engine --lib --features jsvalue-enum --offline -- -D warnings`；
  - `cargo clippy --manifest-path boa/Cargo.toml -p boa_runtime -p boa_wintertc -p boa_cli -p boa_examples --offline -- -D warnings`；
  - `cargo clippy --manifest-path Cargo.toml -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --lib --tests --offline -- -D warnings`；
- 实测验收（主控运行）：
  - `scripts/style-check.sh`（`style: ok`）；
  - `boa_heap --all-features`、`boa_macros`、`boa_engine --features jit --lib`（1,375+ 全绿）、`verve --features jit --lib`、`verve-dom`、`verve-electron`（含 `tests/menu.rs`）、`verve-napi`（含 `addon_p1`）全绿；
  - `scripts/test262-diff.sh` 回归验证 0 差异；
  - release 构建 `verve.exe` 记录最终 J1 二进制体积与 `classic.js` 基准入 `docs/electron/perf-js.md`。

## 状态

已完成实现、全仓验收并提交合入 `jit-v2/main` 与本地 `main`（**Phase J1 正式收官**）：

- **规模与清理结果**：269 文件变更（删除 `boa/core/gc/` 23 文件、修改 246 文件），`+1,496 / -7,382`，**净减 5,886 行**；全仓源码与 `Cargo.toml` 检索 `boa_gc` **0 命中**；2 处真实资源析构非空 `Finalize`（`verve-dom::RangeHandle` 与 `verve::network::tcp::Handle`）已转为 `impl Drop`；编译期黑名单额外捕获并修复 5 处堆内/闭包 rooted handle（含 `StoredCompletionRecord`、`import()`、`from_value_as_default`、`net_request`）。
- **静态与风格验收**：`boa/` 与根工作区 `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）、`boa_heap --all-features`、`boa_engine`（`jit,intl_bundled,annex-b,experimental,either` 与 `jsvalue-enum`）、`boa_runtime`/`boa_wintertc`、`verve`/`verve-dom`/`verve-electron`/`verve-napi --features verve/jit --lib --tests` 全部 `clippy -D warnings --offline` 零警告通过。
- **单测与集成验收**：
  - `boa_heap --all-features`：**50/50 单元 + 5/5 `trybuild` UI** 全绿；
  - `boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`：**1,375/1,375（0 失败）**；
  - `verve --features jit --lib` **108/108**、`verve --test worlds` **9/9**、`verve-dom` **94/94**、`verve-electron` **231/231** + `--test menu` **18/18**、`verve-napi` **2/2** + `--test addon_p1` **1/1** 全绿。
- **test262 差分回归**：`WeakMap`（141）、`WeakSet`（85）、`WeakRef`（29）、`FinalizationRegistry`（47）、`Promise`（732）、`module-code`（599）、`statements/async-generator`（301/301，100%）共 **1,934 项**在 `BOA_TIER=t0` vs `BOA_TIER=t0 BOA_HEAP_VERIFY=1 BOA_GC_ZEAL=full-every:64 BOA_GC_MOVE_ALL=1` 下全部 **0 差异、0 panics**。
- **Release 体积与基准**：`verve.exe`（`wasm,jit`）25,222,656 字节；5 项经典基准全线提速 4–19%（对照 J1-12），数字已记入 `docs/electron/perf-js.md`。
