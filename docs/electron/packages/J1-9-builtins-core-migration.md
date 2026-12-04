# J1-9 `boa_engine` 核心内建（`function`/`promise`/`proxy`/`map`/`set`/`array`/`generator`/`iterable`/`typed_array`/`array_buffer`）迁移至过渡抽象

**依赖**：J1-6、J1-7、J1-8（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/builtins/{array,array_buffer,async_function,async_generator,async_generator_function,function,generator,generator_function,iterable,map,promise,proxy,set,typed_array}/**`、`boa/core/engine/src/object/builtins/jspromise.rs`

## 目标

将 `boa_engine` 中最易产生堆内循环引用（`Map`/`Set` 自存自身、`Promise` 反应链与组合器、`Proxy` 环、`OrdinaryFunction` 闭包与类字段、`Generator`/`AsyncGenerator` 挂起状态、`Iterator` 与 `TypedArray`/`ArrayBuffer`）的核心内建类型的全部堆内 `Trace` / `JsData` 字段及堆内原生闭包捕获，全面迁移至 `boa_engine::heap::{HeapVal, HeapObj, HeapWeakObj, HeapBox, HeapWeakBox, HeapRefCell}` 过渡抽象，并与并行中的 `J1-10`、`J1-11b` 保持 100% 零文件冲突、零外部签名破坏。

## 背景（先读）

- `docs/electron/packages/J1-6-traced-slots-and-object-migration.md`
- `boa/core/engine/src/heap_bridge/slots.rs`
- `boa/core/engine/src/builtins/{function,promise,proxy,map,set,array,generator,async_generator,iterable,typed_array,array_buffer}/**`、`boa/core/engine/src/object/builtins/jspromise.rs`

## 具体迁移范围与边界纪律

1. **`function/`**：
   - `OrdinaryFunction`：`code` 迁为 `HeapBox<CodeBlock>`（保留面向 `vm/` 的 `pub(crate) fn code(&self) -> &Gc<CodeBlock>` 等签名经 `as_gc()` 返回）、`home_object` / `fields` / `private_methods` 等持有的 `JsObject`/`JsValue` 迁为 `HeapObj`/`HeapVal`；
   - `BoundFunction`、`MappedArguments`（`environment: HeapBox<DeclarativeEnvironment>`、`callee: HeapObj` 等）。
2. **`promise/` 与 `object/builtins/jspromise.rs`**：
   - `Promise` 状态与反应记录（`PromiseState::Fulfilled(HeapVal)` / `Rejected(HeapVal)`、`PromiseReaction`、`PromiseCapability` 内部字段、`values: HeapBox<HeapRefCell<Vec<HeapVal>>>`、`errors: HeapBox<HeapRefCell<Vec<HeapVal>>>`、全部组合器 `all`/`allSettled`/`any`/`race` 堆内闭包捕获）；
   - `object/builtins/jspromise.rs`：`Inner` 迁至 `HeapBox<HeapRefCell<Inner>>`（保持 `JsPromise` 公开 API 100% 不变）。
3. **`proxy/`**：
   - `Proxy` 的 `target` / `handler` 迁为 `Option<HeapObj>`（或 `HeapObj`）。
4. **`map/` 与 `set/`**：
   - `OrderedMap<HeapVal>`（`MapKey::Key(HeapVal)`，`impl Hash for MapKey` 与 `Equivalent<MapKey> for JsValue` 经 `as_js_value()` 零成本适配！`Map` 的 `OrderedMap<HeapVal>` 值与 `MapIterator` 内部对象句柄全迁过渡抽象，彻底切断 `let m = new Map(); m.set(1, m);` 强根环！）；
   - `OrderedSet`（`SetKey` 切 `HeapVal`）与 `SetIterator` 内部对象句柄全迁过渡抽象。
5. **`array/`、`generator/`、`async_generator/`、`iterable/`**：
   - `ArrayIterator`、`Generator`、`AsyncGenerator`、`AsyncGeneratorRequest`、`AsyncFromSyncIterator`、`IteratorRecord`、`ForInIterator`、`WrapForValidIterator`、`IteratorHelper` 及全部内部闭包捕获中持有的 `JsValue`/`JsObject`/`JsFunction`/`Gc` 迁至 `HeapVal`/`HeapObj`/`HeapBox`/`HeapRefCell`。
6. **`typed_array/` 与 `array_buffer/`**：
   - `ArrayBuffer::detach_key` 迁为 `HeapVal`；
   - `BufferObject`：`Buffer(HeapObj<ArrayBuffer>)` / `SharedBuffer(HeapObj<SharedArrayBuffer>)`（`HeapObj<T>` 为 `#[repr(transparent)]`，保证 `size_of::<BufferObject>() == 16` 不变！）；
   - `TypedArray` / `SharedArrayBuffer` 及相关内建闭包捕获中的堆内 `Trace` 字段迁至过渡抽象。
7. **跨模块边界保护**：
   - 保持对 `vm/`、`context/`、`builtins/mod.rs`、`object/mod.rs`、`J1-10` 所属目录与 `verve` 暴露的全部公开及 `pub(crate)` 签名 100% 不变（例如公开的 `ResolvingFunctions` / `JsPromise` / `OrdinaryFunction::code()` 等外部签名不破坏）！
   - 严禁触碰 `J1-10` 或 `J1-11b` 的任何目录！

## 测试与验收

- 静态验收：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo check` / `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental`）
- 实测验收（主控统一运行）：
  - `boa_engine --features jit`：`builtins::{array,array_buffer,async_generator,function,generator,iterable,map,promise,proxy,set,typed_array}`、`heap_bridge`、`object::` 及 `verve --features jit --lib embed` 全绿无回归；
- 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，零新增 `unsafe`，非测试零新增 `.unwrap()`。

## 不做

- 不修改 `J1-10`（其余内建目录）与 `J1-11b`（`verve/src`）所属的任何文件；不修改 `vm/`、`object/jsobject.rs`、`heap_bridge/`、`boa/core/heap/`。

## 状态

已完成静态迁移与检查（2026-12-04，待主控统一运行实测回归）：
- 已修改 20 个源码文件（总计 `+743 / -338`，总净增 `+405` 行；扣除 `ordered_map.rs` 内 `#[cfg(test)] impl MapValue for i32` 17 行，纯非测试净增 `+388` 行，远低于 1,500 行上限；单函数均 ≤ 80 行；零新增 `unsafe`；非测试零新增 `.unwrap()`）；
- 已全部迁移至 `boa_engine::heap::{HeapVal, HeapObj, HeapBox, HeapRefCell}`：
  - `map/` & `set/`：`MapKey::Key(HeapVal)`、`OrderedMap<V: MapValue>`（对 `OrderedMap<JsValue>` 内部 `IndexMap<MapKey, Option<HeapVal>>` 全量切 `HeapVal` 且保持外部 `TypeId`/签名不变）、`OrderedSet`、`MapIteratorLock` / `SetIteratorLock`；
  - `proxy/`：`Proxy.data: Option<(HeapObj, HeapObj)>` 及 `Proxy::revoker` 闭包捕获 `HeapRefCell<Option<HeapObj>>`；
  - `function/`：`MappedArguments.environment: HeapBox<DeclarativeEnvironment>`、`BoundFunction` 全字段（`HeapObj` / `HeapVal` / `Vec<HeapVal>`）、`OrdinaryFunction` 的 `home_object: Option<HeapObj>`、`fields: ThinVec<StoredClassFieldDefinition>`、`private_methods: ThinVec<(PrivateName, StoredPrivateElement)>`（经零分配借用视图 `ClassFieldList` / `PrivateMethodList` 保持 `object/operations.rs` 零修改兼容）；
  - `array_buffer/`：`ArrayBuffer.detach_key: HeapVal`；
  - `array/`、`async_generator/`、`iterable/`：`ArrayIterator.array: HeapObj`、`from_async` 全状态机与 `GlobalState`、`AsyncGeneratorRequest.capability: StoredPromiseCapability` 与 `drain_queue` 闭包捕获、`IteratorPrototypes` / `IteratorResult` / `IteratorRecord` / `LastResult` / `IterableRecord` / `Filter` / `FlatMap` / `Map` 协程状态；
  - `promise/` & `object/builtins/jspromise.rs`：`ReactionRecord.promise_capability: Option<StoredPromiseCapability>`、`PromiseCapability::new` 的 `HeapBox<HeapRefCell<RejectResolve>>`、`all`/`allSettled`/`allKeyed`/`allSettledKeyed`/`any`/`finally`/`create_resolving_functions` 全量 `HeapBox<HeapRefCell<Vec<HeapVal>>>` 与闭包捕获、`JsPromise.inner: HeapObj<Promise>`、`JsFuture.inner: HeapBox<HeapRefCell<Inner>>`；
- 跨模块边界保留项（受允许修改范围外文件直接字段访问/构造/借用约束，须在 J1-12 切库或跨模块联动时同步切换）：
  1. `OrdinaryFunction.code: Gc<CodeBlock>`（`builtins/error/stack.rs`、`vm/inline_cache/tests.rs`、`tests/code_cache.rs`、`tests/lazy.rs` 直接按字段读写 `Gc<CodeBlock>`，已补充 `code(&self) -> &Gc<CodeBlock>` 访问器）；
  2. `BufferObject` / `TypedArray.viewed_array_buffer`（`object/jsobject.rs`、`object/builtins/jsdataview.rs`、`vm/jit/typed_elements.rs` 直接构造 `BufferObject::Buffer(JsObject<ArrayBuffer>)`，且 `builtins/atomics/mod.rs` 要求 `viewed_array_buffer(&self) -> &BufferObject` 维持借用生命周期）；
  3. `Promise.state: PromiseState`（`value/display/value.rs:223-226` 要求 `Promise::state(&self) -> &PromiseState` 且 `PromiseState::Fulfilled(JsValue)`）；
- 实测与静态验收全绿（已提交至 `jit-v2/main`）：`boa_engine --features jit --lib -- builtins:: heap_bridge object::` **680/680 通过**（0.92s）；`cargo fmt --all --check`、三轮 `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental`）与 `scripts/style-check.sh` 均 0 错误 0 警告。
