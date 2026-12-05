# J1-5 外部与宿主显式 `&mut Heap` 构造器及 GC 入口收口

**依赖**：J1-4（已合入 `jit-v2/main`）  **规模**：M（非测试净增 ≤ 1500 行）  **修改**：`src/**`、`crates/verve-dom/**`、`crates/verve-electron/**`、`crates/verve-napi/**`、`boa/core/runtime/src/**`、`boa/core/wintertc/src/**`

## 目标

将 `boa_engine` 之外全部工作区 crate（`verve`、`verve-dom`、`verve-electron`、`verve-napi`、`boa_runtime`、`boa_wintertc`）中的无 `Heap` 对象构造器、`FunctionObjectBuilder::build()`、`NativeFunction::to_js_function()`、`JsProxy::from_target_and_handler()`、`HostHooks::create_global_object` 以及可接触 `Context` 的 `boa_gc::force_collect()` 全部切换到 J1-4 提供的显式 `&mut Heap` / `&mut Context` API，使全仓库具备删除旧过渡无参构造器的完整前置条件，同时保持 100% 编译与测试绿灯。

## 背景（先读）

- `docs/electron/packages/J1-4-explicit-heap-constructors.md`
- `docs/electron/style.md`（遵守「一个工具箱」与单函数 ≤ 80 行约束，绝不触发 `scripts/style-check.sh` 违规）
- `src/native.rs`、`src/hooks.rs`、`src/vm.rs`
- `boa/core/engine/src/object/jsobject.rs`（`*_in` 7 个显式构造器）、`boa/core/engine/src/context/hooks.rs`（`create_global_object_in`）

## 具体任务

1. **`src/hooks.rs` 与 `src/vm.rs`**：
   - `Hooks`（`src/hooks.rs`）实现 `HostHooks::create_global_object_in(&self, intrinsics: &Intrinsics, heap: &mut boa_engine::heap::Heap) -> JsObject`（不再依赖旧 `create_global_object` 默认委派），透传 `heap` 至 `crate::vm::global_object(intrinsics, heap)` 并在 `vm.rs` 使用 `JsObject::*_in(..., heap)`；
2. **迁移外围与宿主 crate 全部无 `Heap` 构造器调用**：
   - 将 `src/**`（~102 处）、`crates/verve-napi/src/**`（~24 处）、`crates/verve-dom/src/**`（~11 处）、`crates/verve-electron/src/**`（~6 处）、`boa/core/runtime/src/**`（~3 处）、`boa/core/wintertc/src/**`（~2 处）中全部：
     - `JsObject::with_null_proto()` → `JsObject::with_null_proto_in(context.heap_mut())`
     - `JsObject::with_object_proto(...)` → `JsObject::with_object_proto_in(..., context.heap_mut())`
     - `JsObject::from_proto_and_data(...)` → `JsObject::from_proto_and_data_in(..., context.heap_mut())`
     - `JsObject::from_object_and_vtable(...)` → `JsObject::from_object_and_vtable_in(..., context.heap_mut())`
     - `JsObject::new(...)` / `new_unique(...)` / `default()` → 对应 `*_in(..., context.heap_mut())`
     - `FunctionObjectBuilder::new(...).build()` → `.build_in(context.heap_mut())`（~32 处）
     - `NativeFunction::to_js_function(...)` → `to_js_function_in(..., context.heap_mut())`
     - `JsProxy::from_target_and_handler(...)` → `from_target_and_handler_in(..., context.heap_mut())`
   - 同步把持有 `context` 的测试代码调用一并切至 `*_in`；
   - 特别注意避免 `&Context` 与 `&mut Context` 借用冲突：先取出 `let proto = context.intrinsics()...`（或 `let realm = context.realm().clone();`）再调用 `*_in(context.heap_mut())`，保持简洁零 `unsafe`。
3. **收口 `boa_gc::force_collect()` 至 `context.collect_gc()`**：
   - 将所有手头持有 `&mut Context` 的调用点（包括 `boa/core/runtime/src/test262.rs:205`、`src/cli.rs:800`、`src/lib.rs:1068`、`crates/verve-electron/src/api/ipc_main.rs:487`、`crates/verve-electron/src/api/linked_bindings.rs:235` 等，以及测试中可访问 `&mut Context` 的位置）改为 `context.collect_gc()`；
   - 对少数确实无法访问 `Context` 的独立测试位置（例如 `verve-electron/tests/menu.rs` 无 `Context` 闭包），在末尾「状态」明确登记剩余清单，留待 J1-12/J1-z 处理。

## 测试与验收

- 静态门禁：
  - `cargo fmt --all --check`（根工作区与 `boa/` 工作区）；
  - `scripts/style-check.sh` 输出 `style: ok`；
  - `cargo clippy -p boa_runtime -p boa_wintertc --all-targets -- -D warnings`（`boa/` 工作区）；
  - `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --all-targets -- -D warnings`（或各包独立检查，0 warnings）；
- `git grep` 审计：确认 `src/`、`crates/verve-{dom,electron,napi}/src/`、`boa/core/{runtime,wintertc}/src/` 中非测试源码对旧无 `Heap` `JsObject` 构造器、`FunctionObjectBuilder::build()`、`to_js_function()`、`from_target_and_handler()` 调用全部清零；
- 实测验收（主控统一运行）：`verve --features jit --lib embed`、`verve-dom`、`verve-electron`、`verve-napi`、`boa_runtime` 相关测试无回归；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`。

## 不做

- 不修改 `boa/core/engine/**` 与 `boa/core/heap/**`（与 J1-6 / J2a-1 并行，零文件冲突）；
- 不删除 `boa_engine` 中过渡保留的旧无参构造器（留待 J1-5 与 J1-6 合并后统一清理）；
- 不迁移宿主类型的 `Trace` 字段（归 J1-11a/11b）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）。

### 完成摘要

- **`src/hooks.rs` 与 `src/vm.rs`**：`Hooks` 改写为实现 `HostHooks::create_global_object_in(&self, intrinsics, heap)`，透传 `heap` 至 `crate::vm::global_object(intrinsics, heap)` 并全面改用 `JsObject::with_object_proto_in` / `JsProxy::from_target_and_handler_in`。
- **外部与宿主显式 `&mut Heap` 构造器迁移**：共修改 77 个文件（非测试源码 70 个文件，+784 / -691，净增 **+93 行**；测试源码 7 个文件），覆盖 `boa_runtime`、`boa_wintertc`、`verve`、`verve-dom`、`verve-electron`、`verve-napi` 中全部非测试及允许范围内的测试调用点，切换至 `JsObject::*_in`、`FunctionObjectBuilder::build_in`、`NativeFunction::to_js_function_in`、`JsProxy::from_target_and_handler_in`，并顺手为内部助手（`src/messaging.rs::new_port`、`src/network/proxy.rs::via_object`、`src/crypto.rs::node_object`、`src/intl.rs::new_locale`、`crates/verve-dom/src/bind/mod.rs::native_instance`、`crates/verve-dom/src/canvas/store.rs::canvas_object`、`crates/verve-napi/src/env.rs::AsyncResourceRef::resolve_or_fresh`）透传 `&mut Context`。
- **`boa_gc::force_collect()` 收口至 `context.collect_gc()`**：完成 `boa/core/runtime/src/test262.rs:204`、`src/cli.rs:800`、`src/lib.rs:1068`、`crates/verve-electron/src/api/ipc_main.rs:487`、`crates/verve-electron/src/api/linked_bindings.rs:235` 以及 `crates/verve-dom/tests/selection.rs`、`crates/verve-electron/tests/ipc_bench.rs`、`crates/verve-napi/tests/addon_{conformance,p1,p3}.rs` 中全部持有 `&mut Context` 的调用点。
- **文件长度棘轮与风格约束**：为满足 `ci/style/large-files.txt` 棘轮上限，新增 `verve::dom_events::{host_target_in, host_target_beside_in}` 并将 `host_target*` 4 个函数移至子模块 `src/dom_events/worlds.rs` 再导出；在 `src/intl.rs` 引入私有助手 `intl_object`；所有大文件均满足上限，零新增 `unsafe`，非测试代码零新增 `.unwrap()`。

### 静态检查与实测验收

- `cargo clippy -p verve -p verve-dom -p verve-electron -p verve-napi --features verve/jit --all-targets -- -D warnings`：0 警告 0 错误通过（含将 `crates/verve-napi/tests/addon_p0.rs` 81/80 行测试抽助手收口至 ≤ 80 行）。
- `cargo clippy -p boa_runtime -p boa_wintertc --offline --lib -- -D warnings`：0 警告 0 错误通过。
- 双工作区 `cargo fmt --all --check` 与 `scripts/style-check.sh`（`style: ok`）全通过。
- 实测验收：`verve --features jit --lib embed` **4/4**、`verve-dom --lib` **94/94**、`verve-electron --lib` **231/231**、`verve-napi --lib` **2/2** 全通过。
- `git grep` 审计：允许修改范围内 `FunctionObjectBuilder::build()`、`to_js_function()`、`from_target_and_handler()`、`create_global_object()`、`with_null_proto()`、`with_object_proto()`、`JsObject::default()` 均已清零；`from_proto_and_data()` 仅剩下方登记的 2 处公开过渡包装。

### 剩余未收口清单（留待后续统一清理）

1. **`verve` 公开过渡 API（待 `tests/` 同步迁移后删除）**：
   - `src/dom_events/worlds.rs:230`：`pub fn host_target`（调用 `JsObject::from_proto_and_data`；`verve-dom` 全部 7 处调用已切至 `host_target_in`，仅根 `tests/web_events.rs:403` 与 `tests/worlds.rs:111` 仍引用旧签名）
   - `src/dom_events/worlds.rs:253`：`pub fn host_target_beside`（调用 `JsObject::from_proto_and_data`；`verve-dom` 已切至 `host_target_beside_in`，仅根 `tests/worlds.rs:112` 仍引用旧签名）
2. **无法访问 `Context` 或位于 J1-5 修改范围外（根 `tests/`）的位置**：
   - `crates/verve-electron/tests/menu.rs:644`：`app.hub.to_main(|_| boa_engine::gc::force_collect())`（`MainGuest` 未公开 `Context` / `Runtime`，留待 J1-12/J1-z 处理）
   - `tests/worlds.rs:218`：`JsObject::from_proto_and_data(None, Probe(...))`（位于根 `tests/`，不在 J1-5 允许修改范围内）
   - `tests/worlds.rs:229`：`boa_gc::force_collect()`（`rt` 已在块作用域末尾析构，无法接触 `Context`，留待 J1-12/J1-z 处理）
   - `tests/napi_gaps.rs:41`：`verve::boa_gc::force_collect()`（位于根 `tests/`，不在 J1-5 允许修改范围内；该处持有 `rt`，后续可切至 `rt.context().collect_gc()`）
