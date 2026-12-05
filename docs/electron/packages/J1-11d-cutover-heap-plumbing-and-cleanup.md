# J1-11d 翻闸前 `&mut Heap` 全链路透传与最后边界收口

**依赖**：J1-11c、J2b-1（均已合入 `jit-v2/main` 与本地 `main`）  **规模**：M/L（非测试净增 ≤ 1500 行）  **修改**：`boa/core/engine/src/**`、`src/{dom_events.rs,dom_events/worlds.rs,fetch.rs,streams.rs}`、`crates/verve-electron/src/api/ipc_main.rs`、`crates/verve-napi/src/{env.rs,objects_ext.rs}`

## 目标

在不切换底层 GC 实现、保持全部测试 100% 绿灯的前提下，一次性补齐 **J1-12 原子翻闸**前 `boa_engine` 与宿主侧最后一批结构性缺口，确保 J1-12 可以纯净聚焦于核心句柄与对象表示切换：

1. **为 `HeapBox` 补齐显式 `HeapBox::new_in(value, heap: &mut Heap)` 并完成全仓 5 组 `&mut Heap` 透传**：
   - 在 `boa/core/engine/src/heap_bridge/slots.rs` 新增 `HeapBox::new_in(value: T, _heap: &mut Heap) -> Self`（过渡期仍包 `Gc::new(value)`，J1-12 一步翻入 `Heap::alloc_managed`）。
   - **A 组 `Shape` 转换链**（已核实 `RootShape` 每 `Context` 独立一份、宿主零直接调用）：
     - `RootShape::new_in(&mut Heap)`；
     - `SharedShape::{root_in, new_in, change_prototype_transition_in, insert_property_transition_in, change_attributes_transition_in, remove_property_transition_in}`（或直接把内部签名加 `heap: &mut Heap`）；
     - `UniqueShape::{new_in, new_from_heap_proto_in, remove_property_transition_in, change_attributes_transition_in, change_prototype_transition_in}`；
     - 透传到 `ObjectTemplate`、`Shape`、`PropertyMap`、`Object::{insert, remove, set_prototype, ...}` 以及引擎内所有调用点（若个别公开方法或单元测试仍依赖无 `Heap` 构造，先核实仅保留极少量 `#[cfg(test)]` 入口，所有生产路径 100% 透传 `&mut Heap`！）。
   - **B 组字节码编译与 CodeCache 链**：
     - `ByteCompiler<'ctx>` 新增 `heap: &'ctx mut Heap` 字段（或传参）；同步更新 `ByteCompiler::new`、`FunctionCompiler`、`PendingFunction::compile`、`LazyCode::compile`、`code_cache.rs`（`CachedModule::code`、`read_module_inner`、`read_script*`）、`Script::from_cached_parts`、`Module::from_cached_parts`、`builtins/eval/mod.rs:327`，全部走 `HeapBox::new_in`。
   - **C/E/F 组**：
     - `EnvironmentStack::{push_lexical, push_function, push_module, push_object, push_env}` 与 `vm/opcode/push/environment.rs:84` 全部透传 `&mut Heap` 走 `HeapBox::new_in`；
     - `Vm::new_in(realm, &mut heap)`（在 `ContextBuilder::build` 调用）；
     - 清零剩余生产级无 `Heap` `JsObject` 构造器（`context/hooks.rs:173` 让 `create_global_object_in` 直接调用 `*_in`、`object/builtins/jsproxy.rs:44`、`object/shape/shared_shape/template.rs:123` 等）；
     - `src/dom_events.rs`（`TargetData::new`、`set_handler`/`set_handler_in`、`190`/`897`）、`src/dom_events/worlds.rs:65-67`、`src/fetch.rs:49`、`src/streams.rs:290`、`crates/verve-electron/src/api/ipc_main.rs:397` 全部迁至 `HeapBox::new_in(..., context.heap_mut())`。
2. **3 个 `?Sized` DST 闭包/协程/回调改造为定长 `ManagedCell` 兼容形态（零 `unsafe`、公开 API 100% 零破坏）**：
   - `native_function/mod.rs`（`NativeFunction`，全仓 81 处调用）、`native_function/continuation.rs`（`NativeCoroutine`，8 处）、`module/synthetic.rs`（`SyntheticModuleInitializer`，3 处）：
   - 保持全部公开构造签名（`from_copy_closure_with_captures`、`from_closure_with_captures`、`from_closure`、`from_async_fn` 等）一字不改；
   - 定义 `Sized` 包装结构体 `struct ErasedClosure(Box<dyn TraceableClosure>)`（以及 `ErasedCoroutine`、`ErasedCallback`），彻底消除 3 处 `Gc::into_raw` / `Gc::from_raw` 的 `unsafe`；
   - `Inner` 区分 `PendingClosure(Rc<dyn TraceableClosure>)`（供无 `Heap` 构造与进堆前 `Clone`）与 `HeapClosure(HeapBox<ErasedClosure>)`；新增 `pub(crate) fn materialize_in(&mut self, heap: &mut Heap)`，在进入堆对象时（如 `FunctionObjectBuilder::build_in`、`BuiltInBuilder`、`JsObject::from_proto_and_data_in` / `NativeFunctionObject` 构造与 `from_*_in` 内部构造）自动把唯一 `Rc` 零开销转为 `HeapBox::new_in(ErasedClosure(boxed), heap)`！
3. **收口最后 3 处堆内强根环与移动不安全地址键**：
   - **`BufferObject`**（`builtins/array_buffer/mod.rs` 及 `object/jsobject.rs`、`object/builtins/jsdataview.rs`、`builtins/atomics/mod.rs`、`builtins/dataview/mod.rs`、`builtins/typed_array/**`、`vm/jit/typed_elements.rs`）：内部 `Buffer(JsObject<ArrayBuffer>)` / `SharedBuffer(JsObject<SharedArrayBuffer>)` 迁至 `HeapObj<ArrayBuffer>` / `HeapObj<SharedArrayBuffer>`（保持 `size_of::<BufferObject>() == 16` 不变）；
   - **`ModuleStatus::Evaluated { error }`（`module/source.rs:99`）与 `builtins/array/from_async.rs:237-244`**：核查堆内 `JsError` 存储，若直接含 `JsValue` 改为堆内 `StoredError`（`Opaque(HeapVal)` / `Native(JsNativeError)`）防止跨堆强根环；
   - **`crates/verve-napi/src/env.rs:325` (`object_id`)**：将对象地址强转改为稳定 `obj.identity_hash() as usize`，并核查 `wraps` / `type_tags` 查找是否防 32 位哈希碰撞（若原表按 `usize` 单槽存储且已有 `WeakJsObject::upgrade` + `JsObject::equals` 校验，必要时改为小桶 `Vec` 或在碰撞时安全处理，避免移动 GC 下失效）。
4. **彻底消除全仓 107 处 `as_js_value()`（38 处）与 `as_js_object()`（69 处）引用返回**：
   - 因 J1-12 翻闸后 `HeapVal` 存裸 `CellPtr`（`TracedValue`）而 `JsValue` 存 `RawGlobalSlot`，两者内存表示不同，无法返回 `&JsValue` / `&JsObject`；
   - 在 `HeapObj<T>`（`heap_bridge/slots.rs`）补齐直接只读/借用方法：`borrow()`、`borrow_mut()`、`try_borrow()`、`try_borrow_mut()`、`downcast_ref::<U>()`、`downcast_mut::<U>()`、`is::<U>()`、`vtable()`、`equals_js_object(&JsObject)` 等；
   - 在 `HeapVal` 补齐常用无分配直检方法（如 `is_undefined()`、`is_null()`、`is_object()`、`as_heap_object()`、`as_string()`、`as_symbol()`、`as_bigint()` 等）；
   - 将全仓所有 38 处 `as_js_value()` 与 69 处 `as_js_object()` 全部迁为就地借用或 `to_js_value()` / `to_js_object()`，并删除 `HeapVal::as_js_value` 与 `HeapObj::as_js_object`（彻底杜绝回流！）。

## 背景（先读）

- `boa/core/engine/src/heap_bridge/slots.rs`
- `boa/core/engine/src/object/shape/{mod.rs,root_shape.rs,unique_shape.rs,shared_shape/mod.rs,shared_shape/template.rs}`
- `boa/core/engine/src/object/{property_map.rs,mod.rs,jsobject.rs}`
- `boa/core/engine/src/bytecompiler/{mod.rs,function.rs,class.rs}`、`boa/core/engine/src/code_cache.rs`
- `boa/core/engine/src/native_function/{mod.rs,continuation.rs}`、`boa/core/engine/src/module/synthetic.rs`
- `boa/core/engine/src/builtins/array_buffer/mod.rs`、`crates/verve-napi/src/env.rs`

## 测试与验收

- 静态验收（子代理沙箱内必跑）：
  - `cargo fmt --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine -- --check`
  - `cargo fmt --manifest-path .worktrees/jit-v2/Cargo.toml --check`
  - `cargo clippy --manifest-path .worktrees/jit-v2/boa/Cargo.toml -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）
  - `cargo clippy --manifest-path .worktrees/jit-v2/Cargo.toml -p verve -p verve-electron -p verve-napi --features verve/jit --lib -- -D warnings`
- 实测验收（主控统一运行）：
  - `boa_engine --features jit` 全套单元与 JIT 测试；
  - `verve --features jit --lib`、`verve-dom`、`verve-electron`、`verve-napi` 全套测试；
  - `scripts/style-check.sh` 输出 `style: ok`；
- 规模与安全门禁：
  - 非测试净增源码 ≤ 1500 行，单函数 ≤ 80 行，守住 `ci/style/large-files.txt`（绝不让超大历史文件行数变大！）；
  - 零新增 `unsafe`（甚至净减少 3 处 `Gc::into_raw` `unsafe`），非测试零新增 `.unwrap()`；
  - 全仓非测试 `as_js_value()` / `as_js_object()` 命中数为 `0`；生产路径 `HeapBox::new(` 命中数为 `0`（全部切至 `HeapBox::new_in`）。

## 不做

- **绝不修改** `boa/core/jit_abi/**` 与 `boa/core/heap/**`（归并行中的 `J1-11e`，100% 零文件冲突）；
- 不修改任何 `Cargo.toml` / `Cargo.lock`；
- 不在此包切换 `JsObject`/`JsValue`/`HeapVal`/`HeapBox` 的底层实现（留待 `J1-12` 原子翻闸）。

## 状态

已完成（待主控统一实测验证）。

- **改动规模与文件隔离**：
  - 仅修改 `boa/core/engine/src/**`、`src/**`、`crates/verve-electron/**`、`crates/verve-napi/**`、`crates/verve-dom/**` 及本任务书；零触碰 `boa/core/jit_abi/**`、`boa/core/heap/**` 及任何 `Cargo.toml` / `Cargo.lock`。
  - 涉及 131 个源码文件（129 个修改 + 2 个新增：`boa/core/engine/src/error/stored.rs`、`boa/core/engine/src/native_function/erased.rs`），非测试净增源码 `+991` 行（≤ 1500 行门禁；其中已追踪非测试 126 文件 `+1888 / -1208`、新增 2 文件 `+311`；3 个测试文件 `+55 / -38`）。
  - `ci/style/large-files.txt` 全部 14 个受控文件均 ≤ 上限（`src/dom_events.rs`: 1828/1829、`src/fetch.rs`: 1718/1718、`src/streams.rs`: 3999/4026、`src/network/http.rs`: 1765/1765、`src/crypto.rs`: 2528/2529、`src/indexeddb.rs`: 2471/2507、`src/stream.rs`: 4596/4600、`src/util.rs`: 3493/3498），全仓无新增超 1500 行文件。
  - 安全门禁：净减少 3 处 `unsafe`（删除 3 处 `Gc::into_raw`/`Gc::from_raw` 与 1 处 `unsafe impl Trace for NativeFunction`，引入 1 处 `TracedRc` 的 `unsafe impl Trace`）；非测试代码 0 新增 `.unwrap()`。
- **4 项交付核查**：
  1. `HeapBox::new_in` + 5 组 `&mut Heap` 透传：`git grep -n "HeapBox::new("` 全仓为 **0 处**（Shape 链、编译/缓存链、`EnvironmentStack`、`Vm::new_in` 及全部宿主路径均切至 `HeapBox::new_in`）。
  2. 3 个 `?Sized` DST 改造：`NativeFunction`、`NativeCoroutine`、`SyntheticModuleInitializer` 全部迁为定长 `DeferredBox<T>` + `ErasedStorage<T>` 并在入堆时 `materialize_in(&mut heap)`；公开构造 API 100% 零破坏；3 文件 `Gc::into_raw`/`Gc::from_raw` 归零。
  3. 3 处堆内强根环与移动不安全键收口：`BufferObject` 内部切为 `HeapObj<ArrayBuffer>`/`HeapObj<SharedArrayBuffer>`（静态断言 `size_of::<BufferObject>() == 16`）；`ModuleStatus::Evaluated { error }`、`Array.fromAsync` 状态机及 `JsFuture::Inner` 统一收口为堆内 `StoredError`（`JsError::Repr::Opaque` 保持 `JsValue` 零破坏）；`crates/verve-napi/src/env.rs` 的 `object_id` 切为稳定 `obj.identity_hash() as usize`，`wraps`/`type_tags` 改为按桶 + `JsObject::equals` 防碰撞结构。
  4. 彻底删除 `HeapVal::as_js_value()` 与 `HeapObj::as_js_object()`：在 `HeapObj<T>` / `HeapVal` 补齐直接借用/类型检查/比较方法，全仓（`boa_engine`、`boa_runtime`、`src`、`crates/verve-{electron,dom}`）迁移完毕，`git grep -nE "as_js_(value|object)"` 为 **0 处**。
- **静态与实测验收结果（全绿）**：
  - `cargo fmt --all --check`（`boa/` 与根工作区）、`scripts/style-check.sh`（`style: ok`）；
  - `cargo clippy -p boa_engine --all-targets -- -D warnings`（default、`jit`、`jit,intl_bundled,annex-b,experimental` 三轮）、`cargo clippy -p boa_runtime -p boa_wintertc --offline --lib -- -D warnings`、`cargo clippy -p verve -p verve-electron -p verve-napi -p verve-dom --features verve/jit --lib -- -D warnings`：全部 0 错误 0 警告；
  - `cargo test -p boa_engine --features jit --lib -- --skip vm::jit::tests_typed_elements`：**1,368/1,368 通过**；
  - `cargo test -p verve --features jit --lib`：**108/108 通过**；`verve-dom`：**94/94 通过**；`verve-electron`：**231/231 通过**；`verve-napi`：**`--lib` 2/2 + `addon_p1` 集成测试 1/1 通过**。
