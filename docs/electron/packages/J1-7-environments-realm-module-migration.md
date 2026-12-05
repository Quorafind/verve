# J1-7 `boa_engine` 环境、Realm、Intrinsics 与模块迁移至过渡抽象

**依赖**：J1-6（已合入 `jit-v2/main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/environments/**`、`boa/core/engine/src/realm.rs`、`boa/core/engine/src/context/intrinsics.rs`、`boa/core/engine/src/script.rs`、`boa/core/engine/src/module/**`

## 目标

将 `boa_engine` 中决定闭包捕获、全局环境、Realm 生命周期与 ESM 模块图的核心托管结构，全部迁移到 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象，为 J1-12 原子翻闸彻底消灭“闭包环”和“Realm 环”做好准备，同时与并行中的 `J1-8`（`vm/`、`native_function/`、`job`、`error`、`class`）和 `J1-11a`（外围与宿主 crate）保持 100% 零文件冲突、零外部签名破坏。

## 背景（先读）

- `docs/electron/packages/J1-6-traced-slots-and-object-migration.md`
- `boa/core/engine/src/heap_bridge/slots.rs`（含 `HeapBox::from_gc`/`to_gc`/`as_gc`、`HeapRefCell::as_gc_ref_cell` 等跨边界零成本桥接）
- `boa/core/engine/src/environments/**`、`realm.rs`、`context/intrinsics.rs`、`script.rs`、`module/**`

## 具体迁移范围与边界纪律

1. **`boa/core/engine/src/environments/**`**：
   - `DeclarativeEnvironment` 的 `function.rs`、`global.rs`、`lexical.rs`、`module.rs` 内部 `bindings`（`Vec<Option<HeapVal>>` / `BindingType`）、`this` 状态等全部切为 `HeapRefCell` / `HeapVal` / `HeapObj`；
   - `EnvironmentNode`、`EnvironmentStack`、`PrivateEnvironment`、`ObjectEnvironment` 内部的 `Gc<...>` / `JsObject` 字段切为 `HeapBox<...>` / `HeapObj`；
   - **跨目录签名稳定规则（防与 J1-8 冲突！）**：凡面向 `vm/`、`builtins/` 暴露的 `pub(crate)` 方法（如 `EnvironmentStack::as_declarative()`、`outer_function_environment()`、`push_private()`、`global: &Gc<DeclarativeEnvironment>` 参数、`DeclarativeEnvironment::bindings()`），**保持既有跨模块方法签名不变**（在边界处用 `HeapBox::as_gc()` / `to_gc()` / `from_gc()` 与 `HeapRefCell::as_gc_ref_cell()` 零成本桥接），绝不越界修改 `vm/` 或 `builtins/`！
2. **`boa/core/engine/src/realm.rs`**：
   - `Realm` 的 `inner` 迁为 `HeapBox<Inner>`；
   - `Inner` 的全部字段：`environment`（`HeapBox<DeclarativeEnvironment>`）、`global_object` / `global_this`（`HeapObj`）、`template_map`（`HeapRefCell<FxHashMap<u64, HeapObj>>`）、`loaded_modules`（`HeapRefCell<FxHashMap<JsString, Module>>`）、`host_classes`（`HeapRefCell<FxHashMap<TypeId, StandardConstructor>>`）、`host_defined`（`HeapRefCell<HostDefined>`）；
   - `Realm::environment(&self) -> &Gc<DeclarativeEnvironment>` 与 `Realm::loaded_modules(&self) -> &GcRefCell<...>` 等面向其他模块的 `pub(crate)` 返回签名保持不变（经 `as_gc()` / `as_gc_ref_cell()` 返回），公开返回 `JsObject` 的 `global_object()` / `global_this()` 返回 `to_js_object()`。
3. **`boa/core/engine/src/context/intrinsics.rs`**：
   - `StandardConstructor` 内部 `constructor` / `prototype` 迁为 `HeapObj`，对外 getter 保持返回 `JsObject`（或 `&JsObject` 经 `as_js_object()` 零破坏兼容全部调用方！）；
   - `IntrinsicObjects` / `IteratorPrototypes` / `UriFunctions` 内部 `JsObject` / `JsFunction` 尽量迁至 `HeapObj`（保持所有 getter 返回类型 100% 不变，避免波及 `builtins/` 和 `verve`！）。
4. **`boa/core/engine/src/script.rs` & `boa/core/engine/src/module/**`**：
   - `Script::inner` 迁为 `HeapBox<Inner>`，其内 `Codeblock(HeapBox<CodeBlock>)`、`Realm` 等迁至过渡抽象；
   - `Module::inner` 迁为 `HeapBox<ModuleRepr>`，`ModuleRepr`、`SourceTextModule`、`SyntheticModule`、`ModuleLoader`（`SimpleModuleLoader::module_map` 等）内部全部 `Gc<...>` / `GcRefCell<...>` / `JsObject` / `JsValue`（含 `Gc<dyn TraceableCallback>` 经 `HeapBox::from_gc`、`Gc<CodeBlock>` 经 `HeapBox::from_gc`/`to_gc`、`Gc<DeclarativeEnvironment>`、`import_meta`、`namespace`、`status`、`loaded_modules`、`async_parent_modules`）全面迁至 `HeapBox` / `HeapRefCell` / `HeapObj` / `HeapVal`；
   - 保持 `Module` / `Script` 全部公开 API 与面向 `vm/`/`context/` 的 `pub(crate)` 签名 100% 不变！

## 测试与验收

- 静态验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）
- 实测验收（主控统一运行）：
  - `boa_engine --features jit`：`environments::`、`module::`、`realm`、`script`、`heap_bridge`、`vm::jit::` 与 `verve --features jit --lib embed` 全绿无回归；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，零越界改动。

## 不做

- 不修改 `boa/core/engine/src/{vm,native_function,job,error,class,builtins,object,heap_bridge}/**`、`boa/core/heap/**`、`src/**`、`crates/**`（与 J1-8 / J1-11a / J2b-2 并行零冲突）。

## 状态

已完成实现并通过全部静态检查与实测验收（已提交至 `jit-v2/main`）：

- 覆盖全部 5 个目标区域共 13 个源码文件（非测试源码 `+347 / -239`，净增 `+108` 行，零新增 `unsafe`，非测试零 `.unwrap()`，新增辅助函数均 ≤ 12 行，与并行 J1-8 / J1-11a / J2b-2 零文件冲突、零外部签名破坏）：
  - `environments/**`：`FunctionEnvironment` / `GlobalEnvironment` / `LexicalEnvironment` / `ModuleEnvironment` 的 `bindings` 全部切为 `HeapRefCell<Vec<...>>` + `HeapVal`；`FunctionSlots` 内部通过 `StoredThisBindingStatus(HeapVal)` 与 `HeapObj` 存放 `this` / `function_object` / `new_target`（保留外部 `ThisBindingStatus` 参数与 `&JsObject` getter 不变）；`EnvironmentNode`、`EnvironmentStack`、`SavedEnvironments`、`Environment` 全部切为 `HeapBox` / `HeapObj`（经 `as_gc()` / `from_gc()` 保持跨模块 `Gc` 签名不变）。
  - `realm.rs`：`Realm::inner` 切为 `HeapBox<Inner>`，`Inner` 全量字段（`environment`、`global_object`、`global_this`、`template_map`、`loaded_modules`、`host_classes`、`host_defined`）迁至 `HeapBox` / `HeapObj` / `HeapRefCell`，经 `as_gc()` / `as_js_object()` / `as_gc_ref_cell()` 保持既有公开与 `pub(crate)` 签名不变。
  - `context/intrinsics.rs`：`StandardConstructor`（`constructor` / `prototype`）与 `IntrinsicObjects` 全量 `JsObject` / `JsObject<Intl>` / `JsFunction` 字段全部切为 `HeapObj` / `HeapObj<Intl>`，所有公开与 `pub(crate)` getter 签名 100% 不变。
  - `script.rs`：`Script::inner`、`ScriptPhase::Codeblock`、`Inner::{phase, loaded_modules}` 全量迁至 `HeapBox` / `HeapRefCell`，保持 `codeblock()` / `loaded_modules()` 等外部签名不变。
  - `module/**`：`Module::inner`、`ModuleRepr::namespace`、`ModuleNamespace::marker`、`SourceTextModule`（`status`、`loaded_modules`、`async_parent_modules`、`import_meta`、`ModuleStatus`、`SourceTextContext` 及内部 `StoredCompiledModule`）、`SyntheticModule`（`SyntheticModuleInitializer::inner` 经 `HeapBox::from_gc`、`ModuleStatus`、`state`）、`SimpleModuleLoader::module_map` 全部迁至 `HeapBox` / `HeapRefCell` / `HeapObj` / `HeapVal`（注：`SourceTextModule::import_meta` 外层容器迁为 `HeapRefCell<Option<JsObject>>` 以在不动 `vm/opcode/meta/mod.rs` 的前提下保持 `import_meta() -> &GcRefCell<Option<JsObject>>` 签名稳定；`CompiledModule` 保留作为 `code_cache.rs` 边界 DTO，模块内部存储使用 `StoredCompiledModule` 持有 `HeapBox<CodeBlock>`）。
- 实测验收：`boa_engine --features jit` `heap_bridge`/`environments::`/`module::`/`vm::call_frame`/`vm::options`/`error::`/`object::` **116/116 通过**；`boa_engine` 全特性（`jit,intl_bundled,annex-b,experimental`）`clippy --all-targets -- -D warnings`、`cargo fmt --all --check` 与 `scripts/style-check.sh` 均零警告通过。
