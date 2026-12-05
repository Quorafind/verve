# J1-11c `boa_engine` 跨模块边界残留收口（J1-12 翻闸前扫清最后耦合）

**依赖**：J1-7、J1-8、J1-9、J1-10（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：S/M（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/{builtins/function/mod.rs,builtins/error/stack.rs,builtins/promise/mod.rs,vm/code_block.rs,vm/inline_cache/tests.rs,vm/opcode/meta/mod.rs,bytecompiler/**,code_cache.rs,module/source.rs,value/display/value.rs,job.rs}`、`boa/core/engine/tests/{code_cache.rs,lazy.rs}`

## 目标

一次性解耦 Batch 6（J1-7、J1-8）与 Batch 7（J1-9、J1-10）因目录隔离而登记保留的 5 处跨模块 `Trace` 边界残留，彻底扫清 J1-12 原子翻闸前 `boa_engine` 内部最后一批强根/裸 `Gc` 耦合，同时与并行中的 `J2b-1`（`boa_heap`、`object/jsobject.rs`、`forward_transition.rs`、`heap_bridge/slots.rs`）保持 100% 零文件冲突、零外部 crate（`verve`/`crates/*`）破坏。

## 背景（先读）

- `docs/electron/packages/J1-7-environments-realm-module-migration.md`（`SourceTextModule::import_meta` 备注）
- `docs/electron/packages/J1-8-vm-native-job-error-migration.md`（`Constant::Function`、`JobCallback` 备注）
- `docs/electron/packages/J1-9-builtins-core-migration.md`（`OrdinaryFunction.code`、`Promise.state` 备注）

## 具体收口清单

1. **`OrdinaryFunction.code: Gc<CodeBlock>` → `HeapBox<CodeBlock>`**：
   - 将 `builtins/function/mod.rs` 中的 `OrdinaryFunction.code` 迁为 `HeapBox<CodeBlock>`（保留或提供 `code(&self) -> &Gc<CodeBlock>` 与 `code_boxed(&self) -> &HeapBox<CodeBlock>`）；
   - 同步更新跨模块访问点：`builtins/error/stack.rs`、`vm/inline_cache/tests.rs`、`boa/core/engine/tests/code_cache.rs`、`boa/core/engine/tests/lazy.rs` 以及引擎内所有引用 `func.code` 的位置（先 `git grep "\.code\b"` 查全，严禁越界修改 `object/jsobject.rs` 或 `verve`！）。
2. **`Constant::Function(Gc<CodeBlock>)` → `Constant::Function(HeapBox<CodeBlock>)`**：
   - 将 `vm/code_block.rs` 的 `Constant::Function` 迁为 `HeapBox<CodeBlock>`，并同步更新 `bytecompiler/**`、`code_cache.rs` 与 `vm/**` 全部构造与匹配点（同时核查 `code_cache.rs` 中其他 `Gc<CodeBlock>` / `CompiledModule` 桥接，若可安全收口为 `HeapBox<CodeBlock>` 则一并收口）。
3. **`SourceTextModule::import_meta: HeapRefCell<Option<JsObject>>` → `HeapRefCell<Option<HeapObj>>`**：
   - 将 `module/source.rs` 的 `import_meta` 内层 `Option<JsObject>` 迁为 `Option<HeapObj>`，提供便捷方法如 `get_or_init_import_meta(&self, f: impl FnOnce() -> JsObject) -> JsObject`，同步更新 `vm/opcode/meta/mod.rs`（以及 `module/source.rs` 自身）。
4. **`Promise.state` 堆内存储切至 `HeapVal`**：
   - 将 `builtins/promise/mod.rs` 中 `Promise` 内部状态拆为私有 `StoredPromiseState`（`Pending` / `Fulfilled(HeapVal)` / `Rejected(HeapVal)`）或把 `PromiseState` 变体改为持有 `HeapVal` 并提供访问方法，同步更新 `value/display/value.rs:223-226` 及所有 `Promise::state()` 调用点（先 `git grep "\.state()"` 核查 `verve`/`crates/*` 是否公开依赖 `PromiseState::Fulfilled(JsValue)`，若外部 crate 有依赖则保持公开 `PromiseState` 不变、仅将 `Promise` 内部存储改为 `StoredPromiseState` 并让 `Promise::state()` 返回 `PromiseState` 视图或按需兼容，绝不破坏 `verve` 编译！）。
5. **`JobCallback` 堆内回调迁至 `HeapObj`**：
   - 检查全仓库（含 `src/hooks.rs` 等 `verve` 侧！）对 `JobCallback::callback()` 的全部调用：
     - 若外部均通过 `job.callback().call(...)` 或按值/只读使用且不依赖长生命周期 `&JsFunction`，将 `JobCallback.callback` 迁为 `HeapObj`（或核查 `JsFunction` 是否有 `HeapObj` 兼容封装；若外部严格依赖 `pub const fn callback(&self) -> &JsFunction`，则在「状态」精确记录并保持签名零破坏，绝不破坏 `verve/src/hooks.rs`！）。

## 测试与验收

- 静态验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）
- 实测验收（主控统一运行）：
  - `boa_engine --features jit` 全套 `builtins::promise`、`builtins::function`、`builtins::error`、`module::`、`vm::` 单元测试与 `tests/code_cache.rs`、`tests/lazy.rs` 集成测试；
  - `verve --features jit --lib` 与 `verve-dom`/`verve-electron` 零回归通过；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，非测试零新增 `.unwrap()`。

## 不做

- 不修改 `boa/core/heap/**`、`boa/core/engine/src/object/jsobject.rs`、`boa/core/engine/src/object/shape/shared_shape/forward_transition.rs`、`boa/core/engine/src/heap_bridge/**`（均归并行中的 `J2b-1`，100% 零文件冲突）；
- 不修改 `src/**`、`crates/**`、任何 `Cargo.toml`/`Cargo.lock`；
- 不删除尚被 `boa_engine` 自身单元测试引用的公开 `JsObject` 旧构造器（留待 `J1-12` / `J1-z` 统一收尾）。

## 状态

已完成并实测验收（2026-12-04）：

- **修改规模**：共改动 16 个 Rust 源码文件（其中非测试源码 13 个文件 `+131 / -131`，**非测试净增 `0` 行**；测试文件 3 个 `+11 / -7`，总净增 `+4` 行），零新增 `unsafe`，非测试零新增 `.unwrap()`，新增函数均 ≤ 10 行，与并行中的 `J2b-1` 100% 零文件冲突、与 `verve`/`crates/*` 100% 零破坏兼容；
- **5 项跨模块边界残留全部收口完成**：
  1. **`OrdinaryFunction.code` → `HeapBox<CodeBlock>`**：`builtins/function/mod.rs` 将 `OrdinaryFunction.code` 与 `OrdinaryFunction::new` 迁至 `HeapBox<CodeBlock>`，保留 `code(&self) -> &Gc<CodeBlock>` 并新增 `code_boxed(&self) -> &HeapBox<CodeBlock>`；同步适配 `builtins/error/stack.rs`、`value/display/value.rs`、`vm/jit/call.rs`、`vm/inline_cache/tests.rs`、`src/tests/code_cache.rs`、`src/tests/lazy.rs`；`FunctionParts` 经 `Lent::lend(function.code())` 与 `function.code.to_gc()` 保持 `vm/call_frame/mod.rs` 零修改；
  2. **`Constant::Function` 与 `CodeBlock` 全链路 → `HeapBox<CodeBlock>`**：`vm/code_block.rs` 将 `Constant::Function`、`LazyCode::{get, compile}`、`CodeBlock::{compiled, compiled_eagerly, read_back, resolved, constant_function}` 及 `create_function_object`/`create_function_object_fast` 全部迁至 `HeapBox<CodeBlock>`；同步更新 `bytecompiler/{mod,function,class}.rs`（彻底消除 `bytecompiler` 与 `vm/code_block.rs` 中的 `Gc<CodeBlock>`）、`code_cache.rs`（`Writer.codes`、`collect_code`、`CachedModule::code`、`read_module_inner` 迁至 `HeapBox<CodeBlock>`，仅 `write_script`/`read_script*` 保留与 `script.rs` 对接的 `Gc<CodeBlock>` 签名）及 `module/source.rs`（将 `CompiledModule.codeblock` 直接切为 `HeapBox<CodeBlock>` 并删除冗余 `StoredCompiledModule`）；
  3. **`SourceTextModule::import_meta` → `HeapRefCell<Option<HeapObj>>`**：`module/source.rs` 将内层 `Option<JsObject>` 迁至 `Option<HeapObj>` 并提供 `get_or_init_import_meta(&self, init: impl FnOnce() -> JsObject) -> JsObject`，同步更新 `vm/opcode/meta/mod.rs`；
  4. **`Promise.state` 内部存储 → `HeapVal`**：`builtins/promise/mod.rs` 引入私有 `StoredPromiseState { Pending, Fulfilled(HeapVal), Rejected(HeapVal) }` 替换 `Promise.state`，保持公开 `PromiseState` 不变并将 `Promise::state(&self)` 改为按值返回 `PromiseState`（零修改兼容 `object/builtins/jspromise.rs` 与 `verve`/`crates/*`），同步适配 `builtins/promise/mod.rs` 与 `value/display/value.rs`；
  5. **`JobCallback.callback` → `HeapObj`**：经全仓库核查，所有调用点（`builtins/promise/mod.rs`、`context/hooks.rs`、`src/hooks.rs`）均直接对 `callback()` 链式调用 `.call(...)` / `.get_function_realm(...)` 且不依赖 `&JsFunction` 借用，已将 `job.rs` 中 `JobCallback.callback` 迁为 `HeapObj` 并将 `JobCallback::callback(&self)` 改为返回 `JsFunction`（`verve/src/hooks.rs` 100% 零修改通过编译）。
- **静态与实测验收结果（全绿）**：
  - `cargo fmt --all --check`、`scripts/style-check.sh`（`style: ok`）；
  - `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）：全部 0 错误 0 警告；
  - `cargo test -p boa_engine --features jit --lib -- heap_bridge object:: builtins::promise builtins::function builtins::error module:: vm::inline_cache tests::code_cache tests::lazy`：**164/164 通过**；
  - `cargo test -p boa_engine --features jit --lib vm::jit::tests`：**77/77 非 `tests_typed_elements` JIT 测试通过**（唯二失败为 `main` 基线遗留的 `tests_typed_elements`）；
  - `cargo test -p verve --features jit --lib`：**108/108 通过**；`cargo test -p verve-dom -p verve-electron --lib`：**94/94 + 231/231 通过**。
